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
  SendFlags, ShutdownHow, SockDomain, SockProto, SockType, SpawnSpec, SysOp,
  UnlinkKind, WriteFlags, is_supported_socket, is_valid_file_offset,
  is_valid_file_time,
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
    NetAddr, OpenFlags, ReadDirBuf, ReadFlags, RecvFlags, Result, SendFlags,
    ShutdownHow, SockDomain, SockProto, SockType, SpawnSpec, SysOp, TargetSpec,
    UnlinkKind, Vec, WriteFlags,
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
    pub(super) args_ptrs: Option<Vec<&'static CStr, AllocHandle>>,
    pub(super) env_ptrs: Option<Vec<&'static CStr, AllocHandle>>,
  }

  type MakeStateFn<Init, S> = fn(Init, AllocHandle) -> S;

  pub enum TargetInit<P> {
    Fd(Handle),
    Path {
      dir: Result<DirHandle>,
      path: P,
      follow_symlinks: bool,
    },
    ResolvedPath {
      dir: Result<DirHandle>,
      path: Result<CPath>,
      follow_symlinks: bool,
    },
  }

  pub struct LazyChainState<Init, S, Out> {
    pub(super) init: Option<(Init, MakeStateFn<Init, S>)>,
    pub(super) state: Option<S>,
    pub(super) build: for<'a> fn(&'a mut S, &BuildCtx<'a>) -> Result<SysOp<'a>>,
    pub(super) finish: fn(Cqe, S, Option<Handle>, &FinishCtx<'_>) -> Out,
  }
}

use state::{
  AcceptState, AddrOpState, CloseState, FsyncState, FtruncateState,
  GetCwdState, LazyChainState, LinkAtState, ListenState, MkdirAtState,
  OpenAtState, ReadDirState, ReadState, ReadlinkAtState, RecvFromState,
  RecvState, RenameAtState, SendState, SendToState, SetTimesState,
  ShutdownState, SockNameState, SocketState, SpawnState, StatState, TargetInit,
  UnlinkAtState, WriteState,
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
    if matches!(timed.0, TimedStateInner::Init { cancel_requested: true }) {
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
  pub fn new(domain: SockDomain, ty: SockType, proto: SockProto) -> Self {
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
  pub fn new(listener: Handle) -> Self {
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
  s.peer.and_then(NetAddr::to_socket_addr).map_or_else(
    || Err(Error::with_reason(ErrorKind::Unsupported, Reason::InvalidAddress)),
    |addr| Ok((handle, addr)),
  )
}

impl_leaf_op!(
  AcceptUnix,
  AcceptState,
  Result<(Handle, UnixAddr)>,
  OpMask::ACCEPT
);

impl AcceptUnix {
  pub fn new(listener: Handle) -> Self {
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
  pub fn new(socket: Handle, addr: Result<NetAddr>) -> Self {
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
  pub fn new(socket: Handle, backlog: i32) -> Self {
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

impl_leaf_op!(SockName, SockNameState, Result<SocketAddr>, OpMask::SOCK_NAME);

impl SockName {
  pub(crate) fn new(socket: Handle, peer: bool) -> Self {
    Self(Leaf::new(
      SockNameState { socket, peer, out: None },
      |s, bctx| {
        let fd = bctx.check_target(&s.socket)?;
        s.out = None;
        Ok(SysOp::SockName {
          fd,
          peer: s.peer,
          out: crate::backend::sys::OutMut::new(&mut s.out),
        })
      },
      finish_sockname_ip,
      HandleMode::None,
    ))
  }
}

fn finish_sockname_ip(
  cqe: Cqe,
  s: SockNameState,
  _fh: Option<Handle>,
  _fctx: &FinishCtx<'_>,
) -> Result<SocketAddr> {
  let _ = cqe.result?;
  s.out.and_then(NetAddr::to_socket_addr).map_or_else(
    || Err(Error::with_reason(ErrorKind::Unsupported, Reason::InvalidAddress)),
    Ok,
  )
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
  pub fn new(file: Handle, buf: B, offset: Option<u64>) -> Self {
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
  pub fn new(file: Handle, buf: B, offset: Option<u64>) -> Self {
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
  pub fn new(file: Handle, data_only: bool) -> Self {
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

struct LazyLeaf<Init, S: 'static, Out> {
  init: Option<Init>,
  make_state: fn(Init, AllocHandle) -> S,
  build: for<'a> fn(&'a mut S, &BuildCtx<'a>) -> Result<SysOp<'a>>,
  finish: fn(Cqe, S, Option<Handle>, &FinishCtx<'_>) -> Out,
  handle_mode: HandleMode,
  cancelled: bool,
  active: Option<Leaf<S, Out>>,
}

impl<Init, S: 'static, Out> LazyLeaf<Init, S, Out> {
  const fn new(
    init: Init,
    make_state: fn(Init, AllocHandle) -> S,
    build: for<'a> fn(&'a mut S, &BuildCtx<'a>) -> Result<SysOp<'a>>,
    finish: fn(Cqe, S, Option<Handle>, &FinishCtx<'_>) -> Out,
    handle_mode: HandleMode,
  ) -> Self {
    Self {
      init: Some(init),
      make_state,
      build,
      finish,
      handle_mode,
      cancelled: false,
      active: None,
    }
  }

  fn set_handle_mode(&mut self, mode: HandleMode) {
    self.handle_mode = mode;
    if let Some(leaf) = &mut self.active {
      leaf.set_handle_mode(mode);
    }
  }

  fn materialize(&mut self, alloc: AllocHandle) -> &mut Leaf<S, Out> {
    if self.active.is_none() {
      let init = self.init.take().unwrap_or_else(|| unreachable!());
      let state = (self.make_state)(init, alloc);
      let mut leaf =
        Leaf::new(state, self.build, self.finish, self.handle_mode);
      if self.cancelled {
        crate::model::sealed::Sealed::cancel_inner(&mut leaf);
      }
      self.active = Some(leaf);
    }
    self.active.as_mut().unwrap_or_else(|| unreachable!())
  }
}

impl<Init, S: 'static, Out> OpModel for LazyLeaf<Init, S, Out> {
  type Item = Out;

  #[inline]
  fn poll<'a>(&mut self, cx: Cx<'a>) -> Step<'a, Self::Item> {
    let alloc = cx.alloc();
    self.materialize(alloc).poll(cx)
  }
}

impl<Init, S: 'static, Out> crate::model::sealed::Sealed
  for LazyLeaf<Init, S, Out>
{
  type Out = Out;

  #[inline]
  fn cancel_inner(&mut self) {
    self.cancelled = true;
    if let Some(leaf) = &mut self.active {
      crate::model::sealed::Sealed::cancel_inner(leaf);
    }
  }

  #[inline]
  fn poll_timed<'a>(
    &mut self,
    cx: Cx<'a>,
    duration: Duration,
    timed: &mut TimedDriverState,
  ) -> Step<'a, Self::Out> {
    let alloc = cx.alloc();
    self.materialize(alloc).poll_timed(cx, duration, timed)
  }
}

fn build_lazy_chain<'a, Init, S, Out>(
  lcs: &'a mut LazyChainState<Init, S, Out>,
  bctx: &BuildCtx<'a>,
) -> Result<SysOp<'a>> {
  if lcs.state.is_none() {
    let (init, make_state) = lcs.init.take().unwrap_or_else(|| unreachable!());
    lcs.state = Some(make_state(init, bctx.alloc()));
  }
  let state = lcs.state.as_mut().unwrap_or_else(|| unreachable!());
  (lcs.build)(state, bctx)
}

fn finish_lazy_chain<Init, S, Out>(
  cqe: Cqe,
  mut lcs: LazyChainState<Init, S, Out>,
  fh: Option<Handle>,
  fctx: &FinishCtx<'_>,
) -> Out {
  let state = if let Some(s) = lcs.state.take() {
    s
  } else {
    let (init, make_state) = lcs.init.take().unwrap_or_else(|| unreachable!());
    make_state(init, fctx.alloc())
  };
  (lcs.finish)(cqe, state, fh, fctx)
}

impl<Init: 'static, S: 'static, Out: 'static> IntoLeaf
  for LazyLeaf<Init, S, Out>
{
  type State = LazyChainState<Init, S, Out>;
  type Out = Out;

  fn into_leaf(mut self) -> Leaf<Self::State, Self::Out> {
    assert!(self.active.is_none(), "cannot convert active LazyLeaf into Leaf");
    let init = self.init.take().unwrap_or_else(|| unreachable!());
    let mut leaf = Leaf::new(
      LazyChainState {
        init: Some((init, self.make_state)),
        state: None,
        build: self.build,
        finish: self.finish,
      },
      build_lazy_chain::<Init, S, Out>,
      finish_lazy_chain::<Init, S, Out>,
      self.handle_mode,
    );
    if self.cancelled {
      crate::model::sealed::Sealed::cancel_inner(&mut leaf);
    }
    leaf
  }
}

type OpenAtInit<P> =
  (Result<DirHandle>, Result<CPath>, Option<P>, Result<OpenFlags>, FileMode);

#[must_use = "an operation does nothing until it is run or polled"]
pub struct OpenAt<P = CPath>(
  LazyLeaf<OpenAtInit<P>, OpenAtState, Result<Handle>>,
);

impl<P: IntoPath> OpenAt<P> {
  pub fn new_lazy(
    dir: Result<DirHandle>,
    path: P,
    flags: Result<OpenFlags>,
    mode: FileMode,
  ) -> Self {
    let handle_mode = match flags {
      Ok(f) if f.contains(OpenFlags::DIRECTORY) => HandleMode::CreateOs,
      _ => HandleMode::CreateAutoFixed,
    };
    Self(LazyLeaf::new(
      (dir, Err(Error::cancelled()), Some(path), flags, mode),
      |(dir, pre, raw, flags, mode), alloc| {
        let path = raw.map_or(pre, |p| p.into_cpath_in(alloc));
        OpenAtState { dir, path, flags, mode }
      },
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

impl OpenAt<CPath> {
  pub fn new(
    dir: Result<DirHandle>,
    path: Result<CPath>,
    flags: Result<OpenFlags>,
    mode: FileMode,
  ) -> Self {
    let handle_mode = match flags {
      Ok(f) if f.contains(OpenFlags::DIRECTORY) => HandleMode::CreateOs,
      _ => HandleMode::CreateAutoFixed,
    };
    Self(LazyLeaf::new(
      (dir, path, None, flags, mode),
      |(dir, pre, _, flags, mode), _| OpenAtState {
        dir,
        path: pre,
        flags,
        mode,
      },
      build_openat,
      finish_created,
      handle_mode,
    ))
  }
}

impl<P: IntoPath, D> Io<OpenAt<P>, D> {
  #[inline]
  pub fn os_handle(mut self) -> Self {
    self.model_mut().0.set_handle_mode(HandleMode::CreateOs);
    self
  }
}

impl<P> OpModel for OpenAt<P> {
  type Item = Result<Handle>;

  #[inline]
  fn poll<'a>(&mut self, cx: Cx<'a>) -> Step<'a, Self::Item> {
    self.0.poll(cx)
  }
}

impl<P> crate::model::sealed::Sealed for OpenAt<P> {
  type Out = Result<Handle>;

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

impl<P: 'static> IntoLeaf for OpenAt<P> {
  type State = LazyChainState<OpenAtInit<P>, OpenAtState, Result<Handle>>;
  type Out = Result<Handle>;

  #[inline]
  fn into_leaf(self) -> Leaf<Self::State, Self::Out> {
    self.0.into_leaf()
  }
}

impl<P: 'static> ChainOp for OpenAt<P> {
  const MASK: OpMask = OpMask::OPEN_AT;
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

impl<P: IntoPath> TargetInit<P> {
  fn into_spec(self, alloc: AllocHandle) -> TargetSpec {
    match self {
      Self::Fd(fd) => TargetSpec::Fd(fd),
      Self::Path { dir, path, follow_symlinks } => TargetSpec::Path {
        dir,
        path: path.into_cpath_in(alloc),
        follow_symlinks,
      },
      Self::ResolvedPath { dir, path, follow_symlinks } => {
        TargetSpec::Path { dir, path, follow_symlinks }
      }
    }
  }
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

macro_rules! impl_lazy_op {
  (
    pub struct $name:ident < $($T:ident $(= $def:ty)?),+ > (
      $init:ty,
      $state:ty,
      $out:ty,
      $mask:expr $(,)?
    );
  ) => {
    #[must_use = "an operation does nothing until it is run or polled"]
    pub struct $name<$($T $(= $def)?),+>(LazyLeaf<$init, $state, $out>);

    impl<$($T),+> OpModel for $name<$($T),+> {
      type Item = $out;

      #[inline]
      fn poll<'a>(&mut self, cx: Cx<'a>) -> Step<'a, Self::Item> {
        self.0.poll(cx)
      }
    }

    impl<$($T),+> crate::model::sealed::Sealed for $name<$($T),+> {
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

    impl<$($T: 'static),+> IntoLeaf for $name<$($T),+> {
      type State = LazyChainState<$init, $state, $out>;
      type Out = $out;

      #[inline]
      fn into_leaf(self) -> Leaf<Self::State, Self::Out> {
        self.0.into_leaf()
      }
    }

    impl<$($T: 'static),+> ChainOp for $name<$($T),+> {
      const MASK: OpMask = $mask;
    }
  };
}

impl_lazy_op!(
  pub struct Stat<P = CPath>(
    TargetInit<P>,
    StatState,
    Result<FileStat>,
    OpMask::STAT,
  );
);

fn build_stat<'a>(
  s: &'a mut StatState,
  bctx: &BuildCtx<'a>,
) -> Result<SysOp<'a>> {
  let target = resolve_target(&s.target, bctx)?;
  Ok(SysOp::Stat { target, out: crate::backend::sys::OutMut::new(&mut s.out) })
}

fn finish_stat(
  cqe: Cqe,
  s: StatState,
  _fh: Option<Handle>,
  _fctx: &FinishCtx<'_>,
) -> Result<FileStat> {
  cqe.result.map(|_| s.out)
}

impl<P: IntoPath> Stat<P> {
  pub fn from_path(
    dir: Result<DirHandle>,
    path: P,
    follow_symlinks: bool,
  ) -> Self {
    Self(LazyLeaf::new(
      TargetInit::Path { dir, path, follow_symlinks },
      |init, alloc| StatState {
        target: init.into_spec(alloc),
        out: FileStat::zeroed(),
      },
      build_stat,
      finish_stat,
      HandleMode::None,
    ))
  }
}

impl Stat<CPath> {
  pub fn from_fd(fd: Handle) -> Self {
    Self::from_init(TargetInit::Fd(fd))
  }

  fn from_init(init: TargetInit<CPath>) -> Self {
    Self(LazyLeaf::new(
      init,
      |init, alloc| StatState {
        target: init.into_spec(alloc),
        out: FileStat::zeroed(),
      },
      build_stat,
      finish_stat,
      HandleMode::None,
    ))
  }
}

impl_leaf_op!(ReadDir, ReadDirState, Result<ReadDirBuf>, OpMask::READ_DIR);

impl ReadDir {
  pub fn new(dir: Handle, buf: ReadDirBuf) -> Self {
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

type ReadlinkInit<B, P> = (Result<DirHandle>, Result<CPath>, Option<P>, B);

#[must_use = "an operation does nothing until it is run or polled"]
pub struct ReadlinkAt<B: IoBytesMut + 'static, P = CPath>(
  LazyLeaf<ReadlinkInit<B, P>, ReadlinkAtState<B>, BufResult<usize, B>>,
);

fn build_readlinkat<'a, B: IoBytesMut>(
  s: &'a mut ReadlinkAtState<B>,
  _bctx: &BuildCtx<'a>,
) -> Result<SysOp<'a>> {
  let dir = s.dir.as_ref().map_err(|e| *e)?.raw();
  let path = s.path.as_ref().map_err(|e| *e)?.as_cstr();
  let buf = BufSliceMut::from_uninit(s.buf.as_uninit_mut());
  Ok(SysOp::ReadlinkAt { dir, path, buf })
}

impl<B: IoBytesMut + 'static, P: IntoPath> ReadlinkAt<B, P> {
  pub(crate) fn new_lazy(dir: Result<DirHandle>, path: P, buf: B) -> Self {
    Self(LazyLeaf::new(
      (dir, Err(Error::cancelled()), Some(path), buf),
      |(dir, pre, raw, buf), alloc| {
        let path = raw.map_or(pre, |p| p.into_cpath_in(alloc));
        ReadlinkAtState { dir, path, buf }
      },
      build_readlinkat::<B>,
      finish_bytes_mut_readlink::<B>,
      HandleMode::None,
    ))
  }
}

impl<B: IoBytesMut + 'static> ReadlinkAt<B, CPath> {
  pub fn new(dir: Result<DirHandle>, path: Result<CPath>, buf: B) -> Self {
    Self(LazyLeaf::new(
      (dir, path, None, buf),
      |(dir, pre, _, buf), _| ReadlinkAtState { dir, path: pre, buf },
      build_readlinkat::<B>,
      finish_bytes_mut_readlink::<B>,
      HandleMode::None,
    ))
  }
}

impl<B: IoBytesMut + 'static, P> OpModel for ReadlinkAt<B, P> {
  type Item = BufResult<usize, B>;

  #[inline]
  fn poll<'a>(&mut self, cx: Cx<'a>) -> Step<'a, Self::Item> {
    self.0.poll(cx)
  }
}

impl<B: IoBytesMut + 'static, P> crate::model::sealed::Sealed
  for ReadlinkAt<B, P>
{
  type Out = BufResult<usize, B>;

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

impl<B: IoBytesMut + 'static, P: 'static> IntoLeaf for ReadlinkAt<B, P> {
  type State =
    LazyChainState<ReadlinkInit<B, P>, ReadlinkAtState<B>, BufResult<usize, B>>;
  type Out = BufResult<usize, B>;

  #[inline]
  fn into_leaf(self) -> Leaf<Self::State, Self::Out> {
    self.0.into_leaf()
  }
}

impl<B: IoBytesMut + 'static, P: 'static> ChainOp for ReadlinkAt<B, P> {
  const MASK: OpMask = OpMask::READLINK_AT;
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

type MkdirInit<P> = (Result<DirHandle>, P, FileMode);

impl_lazy_op!(
  pub struct MkdirAt<P = CPath>(
    MkdirInit<P>,
    MkdirAtState,
    Result<()>,
    OpMask::MKDIR_AT,
  );
);

fn build_mkdirat<'a>(
  s: &'a mut MkdirAtState,
  _bctx: &BuildCtx<'a>,
) -> Result<SysOp<'a>> {
  let dir = s.dir.as_ref().map_err(|e| *e)?.raw();
  let path = s.path.as_ref().map_err(|e| *e)?.as_cstr();
  Ok(SysOp::MkdirAt { dir, path, mode: s.mode })
}

impl<P: IntoPath> MkdirAt<P> {
  pub(crate) fn new_lazy(
    dir: Result<DirHandle>,
    path: P,
    mode: FileMode,
  ) -> Self {
    Self(LazyLeaf::new(
      (dir, path, mode),
      |(dir, path, mode), alloc| MkdirAtState {
        dir,
        path: path.into_cpath_in(alloc),
        mode,
      },
      build_mkdirat,
      finish_unit,
      HandleMode::None,
    ))
  }
}

type UnlinkInit<P> = (Result<DirHandle>, Result<CPath>, Option<P>, UnlinkKind);

impl_lazy_op!(
  pub struct UnlinkAt<P = CPath>(
    UnlinkInit<P>,
    UnlinkAtState,
    Result<()>,
    OpMask::UNLINK_AT,
  );
);

fn build_unlinkat<'a>(
  s: &'a mut UnlinkAtState,
  _bctx: &BuildCtx<'a>,
) -> Result<SysOp<'a>> {
  let dir = s.dir.as_ref().map_err(|e| *e)?.raw();
  let path = s.path.as_ref().map_err(|e| *e)?.as_cstr();
  Ok(SysOp::UnlinkAt { dir, path, kind: s.kind })
}

impl<P: IntoPath> UnlinkAt<P> {
  pub(crate) fn new_lazy(
    dir: Result<DirHandle>,
    path: P,
    kind: UnlinkKind,
  ) -> Self {
    Self(LazyLeaf::new(
      (dir, Err(Error::cancelled()), Some(path), kind),
      |(dir, pre, raw, kind), alloc| UnlinkAtState {
        dir,
        path: raw.map_or(pre, |p| p.into_cpath_in(alloc)),
        kind,
      },
      build_unlinkat,
      finish_unit,
      HandleMode::None,
    ))
  }
}

impl UnlinkAt<CPath> {
  pub fn new(
    dir: Result<DirHandle>,
    path: Result<CPath>,
    kind: UnlinkKind,
  ) -> Self {
    Self(LazyLeaf::new(
      (dir, path, None, kind),
      |(dir, pre, _, kind), _| UnlinkAtState { dir, path: pre, kind },
      build_unlinkat,
      finish_unit,
      HandleMode::None,
    ))
  }
}

type RenameInit<P1, P2> = (Result<DirHandle>, P1, Result<DirHandle>, P2);

impl_lazy_op!(
  pub struct RenameAt<P1 = CPath, P2 = CPath>(
    RenameInit<P1, P2>,
    RenameAtState,
    Result<()>,
    OpMask::RENAME_AT,
  );
);

fn build_renameat<'a>(
  s: &'a mut RenameAtState,
  _bctx: &BuildCtx<'a>,
) -> Result<SysOp<'a>> {
  let old_dir = s.old_dir.as_ref().map_err(|e| *e)?.raw();
  let old_path = s.old_path.as_ref().map_err(|e| *e)?.as_cstr();
  let new_dir = s.new_dir.as_ref().map_err(|e| *e)?.raw();
  let new_path = s.new_path.as_ref().map_err(|e| *e)?.as_cstr();
  Ok(SysOp::RenameAt { old_dir, old_path, new_dir, new_path })
}

impl<P1: IntoPath, P2: IntoPath> RenameAt<P1, P2> {
  pub(crate) fn new_lazy(
    old_dir: Result<DirHandle>,
    old_path: P1,
    new_dir: Result<DirHandle>,
    new_path: P2,
  ) -> Self {
    Self(LazyLeaf::new(
      (old_dir, old_path, new_dir, new_path),
      |(old_dir, old_path, new_dir, new_path), alloc| RenameAtState {
        old_dir,
        old_path: old_path.into_cpath_in(alloc.clone()),
        new_dir,
        new_path: new_path.into_cpath_in(alloc),
      },
      build_renameat,
      finish_unit,
      HandleMode::None,
    ))
  }
}

type LinkInit<P1, P2> =
  (Result<DirHandle>, P1, Result<DirHandle>, P2, LinkKind);

impl_lazy_op!(
  pub struct LinkAt<P1 = CPath, P2 = CPath>(
    LinkInit<P1, P2>,
    LinkAtState,
    Result<()>,
    OpMask::LINK_AT,
  );
);

fn build_linkat<'a>(
  s: &'a mut LinkAtState,
  _bctx: &BuildCtx<'a>,
) -> Result<SysOp<'a>> {
  let source_dir = s.source_dir.as_ref().map_err(|e| *e)?.raw();
  let source_path = s.source_path.as_ref().map_err(|e| *e)?.as_cstr();
  let new_dir = s.new_dir.as_ref().map_err(|e| *e)?.raw();
  let new_path = s.new_path.as_ref().map_err(|e| *e)?.as_cstr();
  Ok(SysOp::LinkAt { kind: s.kind, source_dir, source_path, new_dir, new_path })
}

impl<P1: IntoPath, P2: IntoPath> LinkAt<P1, P2> {
  pub(crate) fn new_lazy(
    source_dir: Result<DirHandle>,
    source_path: P1,
    new_dir: Result<DirHandle>,
    new_path: P2,
    kind: LinkKind,
  ) -> Self {
    Self(LazyLeaf::new(
      (source_dir, source_path, new_dir, new_path, kind),
      |(source_dir, source_path, new_dir, new_path, kind), alloc| LinkAtState {
        source_dir,
        source_path: source_path.into_cpath_in(alloc.clone()),
        new_dir,
        new_path: new_path.into_cpath_in(alloc),
        kind,
      },
      build_linkat,
      finish_unit,
      HandleMode::None,
    ))
  }
}

type SetTimesInit<P> = (TargetInit<P>, FileTimeUpdate, FileTimeUpdate);

impl_lazy_op!(
  pub struct SetTimes<P = CPath>(
    SetTimesInit<P>,
    SetTimesState,
    Result<()>,
    OpMask::SET_TIMES,
  );
);

fn build_set_times<'a>(
  s: &'a mut SetTimesState,
  bctx: &BuildCtx<'a>,
) -> Result<SysOp<'a>> {
  if !is_valid_file_time(s.accessed) || !is_valid_file_time(s.modified) {
    return Err(Error::with_reason(
      ErrorKind::InvalidInput,
      Reason::InvalidTimestamp,
    ));
  }
  let target = resolve_target(&s.target, bctx)?;
  Ok(SysOp::SetTimes { target, accessed: s.accessed, modified: s.modified })
}

impl SetTimes<CPath> {
  pub(crate) fn from_fd(
    fd: Handle,
    accessed: FileTimeUpdate,
    modified: FileTimeUpdate,
  ) -> Self {
    Self::from_init((TargetInit::Fd(fd), accessed, modified))
  }

  fn from_init(init: SetTimesInit<CPath>) -> Self {
    Self(LazyLeaf::new(
      init,
      |(t, accessed, modified), alloc| SetTimesState {
        target: t.into_spec(alloc),
        accessed,
        modified,
      },
      build_set_times,
      finish_unit,
      HandleMode::None,
    ))
  }
}

impl<P: IntoPath> SetTimes<P> {
  pub(crate) fn from_path(
    dir: Result<DirHandle>,
    path: P,
    follow_symlinks: bool,
    accessed: FileTimeUpdate,
    modified: FileTimeUpdate,
  ) -> Self {
    Self(LazyLeaf::new(
      (TargetInit::Path { dir, path, follow_symlinks }, accessed, modified),
      |(t, accessed, modified), alloc| SetTimesState {
        target: t.into_spec(alloc),
        accessed,
        modified,
      },
      build_set_times,
      finish_unit,
      HandleMode::None,
    ))
  }
}

type SpawnInit<P, I, E> = (P, I, Option<E>);

impl_lazy_op!(
  pub struct Spawn<P = CPath, I = [P; 0], E = I>(
    SpawnInit<P, I, E>,
    SpawnState,
    Result<Pid>,
    OpMask::SPAWN,
  );
);

fn make_spawn_spec<P, I, E>(
  (path, argv, envp): SpawnInit<P, I, E>,
  alloc: AllocHandle,
) -> Result<SpawnSpec>
where
  P: IntoPath,
  I: IntoIterator<Item = P>,
  E: IntoIterator<Item = P>,
{
  let program = path.into_cpath_in(alloc.clone())?;
  let mut collected = Vec::new_in(alloc.clone());
  for arg in argv {
    collected.push(arg.into_cpath_in(alloc.clone())?);
  }
  let env = match envp {
    Some(list) => {
      let mut out = Vec::new_in(alloc.clone());
      for item in list {
        out.push(item.into_cpath_in(alloc.clone())?);
      }
      Some(out)
    }
    None => None,
  };
  Ok(SpawnSpec { program, args: collected, env })
}

fn finish_spawn(
  cqe: Cqe,
  _s: SpawnState,
  _fh: Option<Handle>,
  _fctx: &FinishCtx<'_>,
) -> Result<Pid> {
  cqe.result.map(|raw| Pid::from_raw(raw as i64))
}

impl<P, A> Spawn<P, A, A>
where
  P: IntoPath,
  A: IntoIterator<Item = P>,
{
  pub(crate) fn new_lazy(path: P, argv: A, envp: Option<A>) -> Self {
    Self::new_lazy_env(path, argv, envp)
  }
}

impl<P, I, E> Spawn<P, I, E>
where
  P: IntoPath,
  I: IntoIterator<Item = P>,
  E: IntoIterator<Item = P>,
{
  pub(crate) fn new_lazy_env(path: P, argv: I, envp: Option<E>) -> Self {
    Self(LazyLeaf::new(
      (path, argv, envp),
      |init, alloc| SpawnState {
        spec: make_spawn_spec(init, alloc),
        args_ptrs: None,
        env_ptrs: None,
      },
      build_spawn,
      finish_spawn,
      HandleMode::None,
    ))
  }
}

fn build_spawn<'a>(
  s: &'a mut SpawnState,
  bctx: &BuildCtx<'a>,
) -> Result<SysOp<'a>> {
  let spec = s.spec.as_ref().map_err(|e| *e)?;
  let args_vec = s.args_ptrs.get_or_insert_with(|| {
    let mut ptrs = Vec::with_capacity_in(spec.args.len(), bctx.alloc());
    for arg in &spec.args {
      // SAFETY: `spec` is pinned in `SpawnState` alongside `args_ptrs` until CQE.
      let cstr: &'static CStr = unsafe { core::mem::transmute(arg.as_cstr()) };
      ptrs.push(cstr);
    }
    ptrs
  });
  let env = if let Some(env_list) = &spec.env {
    let env_vec = s.env_ptrs.get_or_insert_with(|| {
      let mut ptrs = Vec::with_capacity_in(env_list.len(), bctx.alloc());
      for entry in env_list {
        // SAFETY: `spec` is pinned in `SpawnState` alongside `env_ptrs` until CQE.
        let cstr: &'static CStr =
          unsafe { core::mem::transmute(entry.as_cstr()) };
        ptrs.push(cstr);
      }
      ptrs
    });
    // SAFETY: `env_vec` lives for `'a` and borrows strings pinned in `s.spec`.
    let slice: &'a [&'a CStr] =
      unsafe { core::mem::transmute(env_vec.as_slice()) };
    Some(slice)
  } else {
    None
  };
  // SAFETY: `args_vec` lives for `'a` and borrows strings pinned in `s.spec`.
  let args: &'a [&'a CStr] =
    unsafe { core::mem::transmute(args_vec.as_slice()) };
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
  #[allow(clippy::cast_ptr_alignment)]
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
  pub fn new(listener: Handle) -> Self {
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
    MultiStep::Done(cqe, _slot, next_cx) => {
      let is_ok = cqe.result.is_ok();
      let is_cancelled_err =
        matches!(cqe.result, Err(e) if e.kind() == ErrorKind::Cancelled);
      match super::accept_multi_state::resolve_multi_done(
        is_ok,
        is_cancelled_err,
        cancelled,
      ) {
        super::accept_multi_state::MultiDoneOutcome::YieldOkAndEnd
        | super::accept_multi_state::MultiDoneOutcome::YieldOkAndRearm => {
          let Ok(val) = cqe.result else { unreachable!() };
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
        super::accept_multi_state::MultiDoneOutcome::EndStream => {
          (MultiPoll::Yield(Next::End(next_cx)), Some(AcceptMultiMode::Ended))
        }
        super::accept_multi_state::MultiDoneOutcome::RearmSilently => {
          (MultiPoll::Rearm(next_cx), Some(AcceptMultiMode::Idle))
        }
        super::accept_multi_state::MultiDoneOutcome::YieldErrAndEnd => {
          let Err(err) = cqe.result else { unreachable!() };
          (
            MultiPoll::Yield(Next::Item(Err(err), next_cx)),
            Some(AcceptMultiMode::Ended),
          )
        }
      }
    }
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
  #[allow(clippy::cast_ptr_alignment)]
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
  cancelled: bool,
}

impl RecvMulti {
  pub(crate) fn new(socket: Handle, buf_group: u16, flags: RecvFlags) -> Self {
    Self {
      socket,
      buf_group,
      flags,
      mode: RecvMultiMode::Idle,
      cancelled: false,
    }
  }

  pub fn cancel(&mut self) {
    self.cancelled = true;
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
        MultiStep::Done(cqe, _, next_cx) => {
          let is_ok = cqe.result.is_ok();
          let is_eof = matches!(cqe.result, Ok(0));
          let is_cancelled_err =
            matches!(cqe.result, Err(e) if e.kind() == ErrorKind::Cancelled);
          match super::recv_multi_state::resolve_recv_done(
            is_ok,
            is_eof,
            is_cancelled_err,
            self.cancelled,
          ) {
            super::recv_multi_state::RecvDoneOutcome::EofEnd => {
              let _ = next_cx.finish_ctx().resolve_recv_buf(group, cqe);
              self.mode = RecvMultiMode::Ended;
              Next::End(next_cx)
            }
            super::recv_multi_state::RecvDoneOutcome::YieldAndRearm => {
              let res = next_cx.finish_ctx().resolve_recv_buf(group, cqe);
              self.mode = RecvMultiMode::Idle;
              Next::Item(res, next_cx)
            }
            super::recv_multi_state::RecvDoneOutcome::Rearm => {
              self.mode = RecvMultiMode::Idle;
              self.poll_next(next_cx)
            }
            super::recv_multi_state::RecvDoneOutcome::CancelledEnd => {
              self.mode = RecvMultiMode::Ended;
              Next::End(next_cx)
            }
            super::recv_multi_state::RecvDoneOutcome::YieldErrAndEnd => {
              let Err(err) = cqe.result else { unreachable!() };
              self.mode = RecvMultiMode::Ended;
              Next::Item(Err(err), next_cx)
            }
          }
        }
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
    lio
      .block_on(api::readdir(
        &fd,
        ReadDirBuf::with_capacity_in(4096, 64, lio.alloc()),
      ))
      .unwrap()
      .unwrap();
    let sn = lio.block_on(api::local_addr(&fd)).unwrap().unwrap();
    assert!(sn.ip().is_loopback());
    let pn = lio.block_on(api::peer_addr(&fd)).unwrap().unwrap();
    assert!(pn.ip().is_loopback());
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
    let lio = Lio::new_with_backend(Checked::new(backend), 8).unwrap();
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

  #[test]
  fn recv_multi_spurious_cancel_rearms_while_explicit_cancel_ends() {
    let caps = Caps { flags: CapFlags::RECV_MULTI, ..Caps::NONE };
    let backend = ScriptedBackend::new().with_caps(caps);
    let lio = Lio::new_with_backend(Checked::new(backend.clone()), 8).unwrap();
    lio.register_buf_group(1, 16, 4).unwrap();

    let seen = Rc::new(RefCell::new(Vec::new()));
    let sink = seen.clone();
    let task = api::recv_multi(&Handle::stdin(), 1, None)
      .with_lio(&lio)
      .for_each(move |item| sink.borrow_mut().push(item));

    assert_eq!(backend.in_flight().len(), 1);
    let id0 = backend.in_flight()[0];
    backend.complete_err(id0, Error::cancelled());
    lio.try_run().unwrap();
    assert!(seen.borrow().is_empty());
    assert_eq!(backend.in_flight().len(), 1);

    let id1 = backend.in_flight()[0];
    assert!(task.cancel());
    backend.complete_err(id1, Error::cancelled());
    lio.try_run().unwrap();
    assert!(seen.borrow().is_empty());
    assert!(backend.in_flight().is_empty());
  }
}
