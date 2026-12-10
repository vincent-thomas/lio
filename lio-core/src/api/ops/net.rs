#[allow(clippy::wildcard_imports)]
use super::*;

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
