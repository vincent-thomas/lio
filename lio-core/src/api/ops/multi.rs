#[allow(clippy::wildcard_imports)]
use super::*;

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
      match crate::api::accept_multi_state::resolve_multi_done(
        is_ok,
        is_cancelled_err,
        cancelled,
      ) {
        crate::api::accept_multi_state::MultiDoneOutcome::YieldOkAndEnd => {
          let Ok(val) = cqe.result else { unreachable!() };
          let fctx = next_cx.finish_ctx();
          let h = if is_fixed {
            fctx.adopt_allocated_fixed(val)
          } else {
            fctx.adopt_raw_handle(val)
          };
          (
            MultiPoll::Yield(Next::Item(Ok(h), next_cx)),
            Some(AcceptMultiMode::Ended),
          )
        }
        crate::api::accept_multi_state::MultiDoneOutcome::YieldOkAndRearm => {
          let Ok(val) = cqe.result else { unreachable!() };
          let fctx = next_cx.finish_ctx();
          let h = if is_fixed {
            fctx.adopt_allocated_fixed(val)
          } else {
            fctx.adopt_raw_handle(val)
          };
          (
            MultiPoll::Yield(Next::Item(Ok(h), next_cx)),
            Some(AcceptMultiMode::Idle),
          )
        }
        crate::api::accept_multi_state::MultiDoneOutcome::EndStream => {
          (MultiPoll::Yield(Next::End(next_cx)), Some(AcceptMultiMode::Ended))
        }
        crate::api::accept_multi_state::MultiDoneOutcome::RearmSilently => {
          (MultiPoll::Rearm(next_cx), Some(AcceptMultiMode::Idle))
        }
        crate::api::accept_multi_state::MultiDoneOutcome::YieldErrAndEnd => {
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
    loop {
      if matches!(self.mode, RecvMultiMode::Idle)
        && let Err(err) = crate::ready_in_stream!(cx, ArmRecvMulti(self))
      {
        return Next::Item(Err(err), cx);
      }
      let group = self.buf_group;
      match &mut self.mode {
        RecvMultiMode::Idle => unreachable!(),
        RecvMultiMode::Ended => return Next::End(cx),
        RecvMultiMode::Multi(ticket) => match ticket.poll_next(cx) {
          MultiStep::Pending(p) => return Next::Pending(p),
          MultiStep::More(cqe, next_cx) => {
            let res = next_cx.finish_ctx().resolve_recv_buf(group, cqe);
            return Next::Item(res, next_cx);
          }
          MultiStep::Done(cqe, _, next_cx) => {
            let is_ok = cqe.result.is_ok();
            let is_eof = matches!(cqe.result, Ok(0));
            let is_cancelled_err =
              matches!(cqe.result, Err(e) if e.kind() == ErrorKind::Cancelled);
            match crate::api::recv_multi_state::resolve_recv_done(
              is_ok,
              is_eof,
              is_cancelled_err,
              self.cancelled,
            ) {
              crate::api::recv_multi_state::RecvDoneOutcome::EofEnd => {
                let _ = next_cx.finish_ctx().resolve_recv_buf(group, cqe);
                self.mode = RecvMultiMode::Ended;
                return Next::End(next_cx);
              }
              crate::api::recv_multi_state::RecvDoneOutcome::YieldAndEnd => {
                let res = next_cx.finish_ctx().resolve_recv_buf(group, cqe);
                self.mode = RecvMultiMode::Ended;
                return Next::Item(res, next_cx);
              }
              crate::api::recv_multi_state::RecvDoneOutcome::YieldAndRearm => {
                let res = next_cx.finish_ctx().resolve_recv_buf(group, cqe);
                self.mode = RecvMultiMode::Idle;
                return Next::Item(res, next_cx);
              }
              crate::api::recv_multi_state::RecvDoneOutcome::Rearm => {
                self.mode = RecvMultiMode::Idle;
                cx = next_cx;
              }
              crate::api::recv_multi_state::RecvDoneOutcome::CancelledEnd => {
                self.mode = RecvMultiMode::Ended;
                return Next::End(next_cx);
              }
              crate::api::recv_multi_state::RecvDoneOutcome::YieldErrAndEnd => {
                let Err(err) = cqe.result else { unreachable!() };
                self.mode = RecvMultiMode::Ended;
                return Next::Item(Err(err), next_cx);
              }
            }
          }
        },
      }
    }
  }
}
