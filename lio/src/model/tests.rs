use alloc_crate::rc::Rc;
use alloc_crate::vec;
use alloc_crate::vec::Vec;
use core::cell::Cell;
use core::future::{Future, IntoFuture};
use core::sync::atomic::{AtomicUsize, Ordering};
use core::time::Duration;

use crate::backend::Checked;
use crate::backend::sys::{
  CapFlags, Caps, CqeFlags, Link, OpId, OpMask, ReadFlags, RecvFlags, SysOp,
};
use crate::backend::testing::{POISON, ScriptedBackend};
use crate::buf::{BufResult, InlineScratch, IoBufMut, IoBytes, RecvBuf, Slice};
use crate::driver::ops::RacedCleanup;
use crate::driver::{Lio, LioConfig, WeakDriver};
use crate::error::{Error, ErrorKind, Reason, Result};
use crate::handle::{Handle, OpTarget, RawCloseFn, RawHandle};
use crate::model::{
  BuildCtx, Cx, FinishCtx, HandleMode, Io, Leaf, LocalWaker, MultiStep,
  MultiTicket, Next, OpModel, OpStream, Step, Transition,
};

struct ReadState<B: IoBufMut> {
  fd: Handle,
  buf: B,
  scratch: B::Scratch,
}

fn build_read<'b, B: IoBufMut>(
  s: &'b mut ReadState<B>,
  bctx: &BuildCtx<'b>,
) -> Result<SysOp<'b>> {
  let fd = bctx.check_target(&s.fd)?;
  let bufs = s.buf.fill_slices_mut(&mut s.scratch);
  Ok(SysOp::Read { fd, bufs, offset: None, flags: ReadFlags::empty() })
}

fn finish_read<B: IoBufMut>(
  cqe: crate::backend::sys::Cqe,
  mut s: ReadState<B>,
  _fh: Option<Handle>,
  _fctx: &FinishCtx<'_>,
) -> BufResult<usize, B> {
  let res = cqe.result.inspect(|&n| {
    // SAFETY: backend initialized `n` bytes in `s.buf`.
    unsafe { s.buf.set_init(n) };
  });
  (res, s.buf)
}

fn mock_read<B: IoBufMut + 'static>(
  fd: &Handle,
  buf: B,
) -> Io<Leaf<ReadState<B>, BufResult<usize, B>>> {
  Io::new(Leaf::new(
    ReadState { fd: fd.clone(), buf, scratch: Default::default() },
    build_read::<B>,
    finish_read::<B>,
    HandleMode::None,
  ))
}

fn mock_socket(auto_fixed: bool) -> Io<Leaf<(), Result<Handle>>> {
  Io::new(Leaf::new(
    (),
    |(), _| {
      Ok(SysOp::Socket {
        domain: crate::backend::sys::SockDomain::IPV4,
        ty: crate::backend::sys::SockType::STREAM,
        proto: crate::backend::sys::SockProto::TCP,
      })
    },
    |cqe, (), fixed, fctx| {
      let raw = cqe.result?;
      Ok(match fixed {
        Some(h) => h,
        None => fctx.adopt_raw_handle(raw),
      })
    },
    if auto_fixed { HandleMode::CreateAutoFixed } else { HandleMode::CreateOs },
  ))
}

#[test]
fn consumers_await_when_done_detach_cancel_and_send_with() {
  let backend = ScriptedBackend::auto(Ok(3));
  let lio = Lio::new_with_backend(Checked::new(backend), 8).unwrap();
  let fd = Handle::stdin();

  let (res, buf) =
    lio.block_on(mock_read(&fd, Vec::<u8>::with_capacity(8))).unwrap();
  assert_eq!(res.unwrap(), 3);
  assert_eq!(buf, [POISON, POISON, POISON]);

  let detached_ran = Rc::new(Cell::new(false));
  let flag = detached_ran.clone();
  let task = mock_read(&fd, Vec::<u8>::with_capacity(4))
    .with_lio(&lio)
    .when_done(move |(r, _)| {
      assert_eq!(r.unwrap(), 3);
      flag.set(true);
    });
  drop(task);
  lio.try_run().unwrap();
  assert!(detached_ran.get());

  let rx =
    mock_read(&fd, Vec::<u8>::with_capacity(4)).with_lio(&lio).send_local();
  let (res2, buf2) = rx.recv().unwrap();
  assert_eq!(res2.unwrap(), 3);
  assert_eq!(buf2.len(), 3);
}

#[test]
fn task_explicit_cancel_and_bounded_capacity_backpressure() {
  let backend = ScriptedBackend::new();
  let cfg =
    LioConfig { op_capacity: 4, task_capacity: 2, growable_tasks: false };
  let lio = Lio::new_with_config(
    Checked::new(backend.clone()),
    cfg,
    alloc_crate::alloc::Global,
  )
  .unwrap();
  let fd = Handle::stdin();

  let t1 = mock_read(&fd, Vec::<u8>::with_capacity(4))
    .with_lio(&lio)
    .try_when_done(|_| panic!("t1 was cancelled"))
    .unwrap();
  let _t2 = mock_read(&fd, Vec::<u8>::with_capacity(4))
    .with_lio(&lio)
    .try_when_done(|_| {})
    .unwrap();
  let full = mock_read(&fd, Vec::<u8>::with_capacity(4))
    .with_lio(&lio)
    .try_when_done(|_| {});
  assert!(full.is_err());

  assert!(t1.cancel());
  assert_eq!(backend.cancelled(), [OpId(0)]);
  backend.complete_ok(OpId(1), 2);
  lio.try_run().unwrap();
  lio.run_timeout(Duration::from_millis(1)).unwrap();
}

#[test]
fn atomic_soft_cancel_recovers_buffer_and_raced_bytes() {
  let backend = ScriptedBackend::new();
  let lio = Lio::new_with_backend(Checked::new(backend.clone()), 4).unwrap();
  let fd = Handle::stdin();

  let mut io_fut =
    mock_read(&fd, Vec::<u8>::with_capacity(6)).with_lio(&lio).into_future();
  let waker = core::task::Waker::noop();
  let mut tcx = core::task::Context::from_waker(waker);
  assert!(core::pin::Pin::new(&mut io_fut).poll(&mut tcx).is_pending());
  assert_eq!(backend.in_flight(), [OpId(0)]);

  io_fut.cancel();
  assert_eq!(backend.cancelled(), [OpId(0)]);
  backend.complete_ok(OpId(0), 4);
  lio.try_run().unwrap();
  let core::task::Poll::Ready((raced, buf)) =
    core::pin::Pin::new(&mut io_fut).poll(&mut tcx)
  else {
    panic!("expected Ready after raced completion");
  };
  assert_eq!(raced.unwrap(), 4);
  assert_eq!(buf.len(), 4);
}

#[test]
fn timeout_linked_sqes_and_timer_wheel_fallback() {
  let linked_caps = Caps {
    flags: CapFlags::LINKED_SQES,
    max_chain_len: 4,
    chain_ops: OpMask::READ | OpMask::LINK_TIMEOUT,
    ..Caps::NONE
  };
  let b_linked = ScriptedBackend::new().with_caps(linked_caps);
  let lio_l = Lio::new_with_backend(Checked::new(b_linked.clone()), 8).unwrap();
  let fd = Handle::stdin();

  let rx = mock_read(&fd, Vec::<u8>::with_capacity(8))
    .timeout(Duration::from_millis(20))
    .with_lio(&lio_l)
    .send_local();
  assert_eq!(b_linked.in_flight(), [OpId(0), OpId(1)]);
  assert_eq!(b_linked.op_meta(OpId(0)).unwrap().link, Link::Soft);
  assert_eq!(b_linked.op_meta(OpId(1)).unwrap().mask, OpMask::LINK_TIMEOUT);
  b_linked.complete_err(OpId(0), Error::cancelled());
  b_linked.complete_err(OpId(1), Error::timed_out());
  let (res, buf) = rx.recv().unwrap();
  assert_eq!(res.unwrap_err().kind(), ErrorKind::TimedOut);
  assert_eq!(buf.capacity(), 8);

  let b_wheel = ScriptedBackend::new();
  let lio_w = Lio::new_with_backend(Checked::new(b_wheel), 8).unwrap();
  let (res_w, buf_w) = lio_w
    .block_on(
      mock_read(&fd, Vec::<u8>::with_capacity(5))
        .timeout(Duration::from_millis(5)),
    )
    .unwrap();
  assert_eq!(res_w.unwrap_err().kind(), ErrorKind::TimedOut);
  assert_eq!(buf_w.capacity(), 5);
}

#[test]
fn fixed_handle_allocation_close_and_foreign_driver_rejection() {
  let caps =
    Caps { flags: CapFlags::FIXED_FILES, fixed_files: 1, ..Caps::NONE };
  let backend = ScriptedBackend::auto(Ok(99)).with_caps(caps);
  let lio = Lio::new_with_backend(Checked::new(backend.clone()), 8).unwrap();
  let other = Lio::new_with_backend(ScriptedBackend::auto(Ok(0)), 4).unwrap();

  let h_fixed = lio.block_on(mock_socket(true)).unwrap().unwrap();
  assert!(h_fixed.is_fixed());
  let h_os_fallback = lio.block_on(mock_socket(true)).unwrap().unwrap();
  assert!(!h_os_fallback.is_fixed());

  let (foreign_err, ret_buf) =
    other.block_on(mock_read(&h_fixed, Vec::<u8>::with_capacity(4))).unwrap();
  assert_eq!(foreign_err.unwrap_err().reason(), Some(Reason::ForeignDriver));
  assert_eq!(ret_buf.capacity(), 4);

  drop(h_fixed);
  lio.try_run().unwrap();
}

#[test]
fn abandoned_raced_handle_and_multishot_buf_ring_cleanup() {
  static RAW_CLOSED: AtomicUsize = AtomicUsize::new(0);
  unsafe fn track_close(raw: RawHandle) {
    RAW_CLOSED.fetch_add(raw.0 as usize, Ordering::SeqCst);
  }
  struct CustomCloseBackend(ScriptedBackend);
  impl crate::backend::IoBackend for CustomCloseBackend {
    fn init(&mut self, c: usize, a: crate::alloc::AllocHandle) -> Result<()> {
      self.0.init(c, a)
    }
    fn now(&self) -> crate::time::Instant {
      self.0.now()
    }
    fn raw_close(&self) -> RawCloseFn {
      // SAFETY: `track_close` records synthetic test handle closes.
      unsafe { RawCloseFn::new(track_close) }
    }
    fn capabilities(&self) -> Caps {
      self.0.capabilities()
    }
    fn buf_rings(&mut self) -> Option<&mut dyn crate::backend::sys::BufRings> {
      self.0.buf_rings()
    }
    fn submit(
      &mut self,
      b: &[crate::backend::sys::Submission<'_>],
      d: &mut crate::backend::sys::Completions<'_>,
    ) -> Result<()> {
      self.0.submit(b, d)
    }
    fn wait(
      &mut self,
      t: Option<Duration>,
      d: &mut crate::backend::sys::Completions<'_>,
    ) -> Result<()> {
      self.0.wait(t, d)
    }
    fn cancel(
      &mut self,
      id: OpId,
      d: &mut crate::backend::sys::Completions<'_>,
    ) {
      self.0.cancel(id, d);
    }
  }

  RAW_CLOSED.store(0, Ordering::SeqCst);
  let caps = Caps { flags: CapFlags::RECV_MULTI, ..Caps::NONE };
  let scripted = ScriptedBackend::new().with_caps(caps);
  let lio = Lio::new_with_backend(
    Checked::new(CustomCloseBackend(scripted.clone())),
    8,
  )
  .unwrap();

  let sock_task = mock_socket(false).with_lio(&lio).when_done(|_| {});
  assert!(sock_task.cancel());
  scripted.complete_ok(OpId(0), 42);
  lio.try_run().unwrap();
  assert_eq!(RAW_CLOSED.load(Ordering::SeqCst), 42);

  lio.register_buf_group(3, 16, 2).unwrap();
  verify_multishot_recv(&lio, &scripted);
}

unsafe fn build_recv_multi(
  ptr: *mut u8,
  lease: *const (),
  _: &crate::alloc::AllocHandle,
) -> Result<SysOp<'static>> {
  // SAFETY: `ptr` points to `(Handle, u16)` pinned in `OpSlot`.
  let (h, grp) = unsafe { &*(ptr as *const (Handle, u16)) };
  let target = h.checked_target(lease)?;
  Ok(SysOp::RecvMulti {
    fd: target,
    buf_group: *grp,
    flags: RecvFlags::empty(),
  })
}

struct RecvMultiStream(Option<MultiTicket<(Handle, u16)>>, Handle, u16);

impl OpStream for RecvMultiStream {
  type Item = Result<RecvBuf>;
  fn poll_next<'a>(&mut self, cx: Cx<'a>) -> Next<'a, Self::Item> {
    if self.0.is_none() {
      let key = {
        let mut d = cx.driver().borrow_mut();
        let task = cx.task_key_in(&mut d);
        let grp = self.2;
        d.submit_multi_in_slot(
          (self.1.clone(), grp),
          build_recv_multi,
          RacedCleanup::ReplenishBuf { group: grp },
          task,
        )
        .ok()
      };
      let Some(k) = key else {
        return Next::Pending(cx.park());
      };
      self.0 = Some(MultiTicket::new(k, WeakDriver::from_rc(cx.driver())));
    }
    let mt = self.0.as_mut().unwrap();
    match mt.poll_next(cx) {
      MultiStep::Pending(p) => Next::Pending(p),
      MultiStep::More(cqe, cx) => {
        let buf = cx.finish_ctx().resolve_recv_buf(self.2, cqe);
        Next::Item(buf, cx)
      }
      MultiStep::Done(cqe, _, cx) => {
        self.0 = None;
        if cqe.buf_id().is_some() {
          let buf = cx.finish_ctx().resolve_recv_buf(self.2, cqe);
          Next::Item(buf, cx)
        } else {
          Next::End(cx)
        }
      }
    }
  }
}

fn verify_multishot_recv(lio: &Lio, scripted: &ScriptedBackend) {
  let mut stream = crate::model::IoStream::on(
    RecvMultiStream(None, Handle::stdin(), 3),
    lio.clone(),
  );
  let res = lio
    .block_on_future(async {
      let mut fut = stream.next();
      let waker = core::task::Waker::noop();
      let mut tcx = core::task::Context::from_waker(waker);
      assert!(core::pin::Pin::new(&mut fut).poll(&mut tcx).is_pending());
      let id = scripted.in_flight()[0];
      scripted.complete_provided_buf(id, 3, b"pkt1", true);
      lio.try_run().unwrap();
      let item = fut.await.unwrap().unwrap();
      assert_eq!(&*item, b"pkt1");
      assert_eq!(scripted.available_bufs(3).len(), 1);
      drop(item);
      lio.try_run().unwrap();
      assert_eq!(scripted.available_bufs(3).len(), 2);
      scripted.complete_with_flags(id, Ok(0), CqeFlags::empty(), 0);
      lio.try_run().unwrap();
      stream.next().await
    })
    .unwrap();
  assert!(res.is_none());
}

crate::op_states! {
  struct TwoReads(TwoReadsState) -> Result<Vec<u8>> {
    fields {
      fd: Handle,
    }
    steps(this, cx) {
      First(op: Leaf<ReadState<Vec<u8>>, BufResult<usize, Vec<u8>>>) -> Second => {
        let (res, buf) = crate::ready!(cx, op);
        let _ = crate::try_ok!(cx, res);
        mock_read(&this.fd, buf).into_model()
      }
      Second(op: Leaf<ReadState<Vec<u8>>, BufResult<usize, Vec<u8>>>) => {
        let (res, buf) = crate::ready!(cx, op);
        res.map(|_| buf)
      }
    }
  }
}

type SliceWriteLeaf<B> =
  Leaf<(Handle, Slice<B>, InlineScratch<1>), BufResult<usize, Slice<B>>>;

crate::op_states! {
  struct LoopSlice[B: IoBytes + 'static](LoopSliceState[B]) -> BufResult<(), B> {
    fields {
      fd: Handle,
      pos: usize,
    }
    states(this, cx) {
      Step(op: SliceWriteLeaf<B>) => {
        let (res, slice) = crate::ready!(cx, op);
        let buf = slice.into_inner();
        match res {
          Err(e) => Transition::Done((Err(e), buf)),
          Ok(n) => {
            this.pos += n;
            if this.pos >= buf.as_slice().len() {
              Transition::Done((Ok(()), buf))
            } else {
              Transition::Next(LoopSliceState::Step(make_slice_write(&this.fd, buf, this.pos)))
            }
          }
        }
      }
    }
  }
}

fn make_slice_write<B: IoBytes + 'static>(
  fd: &Handle,
  buf: B,
  pos: usize,
) -> SliceWriteLeaf<B> {
  Leaf::new(
    (fd.clone(), Slice::from_offset(buf, pos), InlineScratch::default()),
    |(h, s, scr), bctx| {
      let target: OpTarget = bctx.check_target(h)?;
      let bufs = crate::buf::IoBuf::fill_slices(s, scr);
      Ok(SysOp::Write {
        fd: target,
        bufs,
        offset: None,
        flags: crate::backend::sys::WriteFlags::empty(),
      })
    },
    |cqe, (_, s, _), _, _| (cqe.result, s),
    HandleMode::None,
  )
}

#[test]
fn op_states_steps_and_states_and_self_waker() {
  let backend = ScriptedBackend::auto(Ok(2));
  let lio = Lio::new_with_backend(Checked::new(backend), 8).unwrap();
  let fd = Handle::stdin();

  let two = TwoReads::from_parts(
    TwoReadsState::First(mock_read(&fd, Vec::with_capacity(4)).into_model()),
    fd.clone(),
  );
  let out = lio.block_on(two).unwrap().unwrap();
  assert_eq!(out.len(), 2);

  let data = vec![1u8, 2, 3, 4];
  let writer = LoopSlice::from_parts(
    LoopSliceState::Step(make_slice_write(&fd, data, 0)),
    fd,
    0,
  );
  let (wres, wbuf) = lio.block_on(writer).unwrap();
  wres.unwrap();
  assert_eq!(wbuf, [1, 2, 3, 4]);

  struct SelfWake(u8, Option<LocalWaker>);
  impl OpModel for SelfWake {
    type Item = u8;
    fn poll<'a>(&mut self, mut cx: Cx<'a>) -> Step<'a, u8> {
      self.0 += 1;
      if self.0 < 3 {
        let w = cx.waker();
        w.clone().wake();
        w.wake();
        self.1 = Some(cx.waker());
        Step::Pending(cx.park())
      } else {
        Step::Done(self.0, cx)
      }
    }
  }
  let done = Rc::new(Cell::new(0u8));
  let d2 = done.clone();
  Io::on(SelfWake(0, None), lio.clone()).when_done(move |v| d2.set(v));
  while done.get() == 0 {
    lio.try_run().unwrap();
  }
  assert_eq!(done.get(), 3);
}

#[test]
fn fixed_handle_drop_submits_close_fixed_immediately_and_batches_in_poll() {
  let caps =
    Caps { flags: CapFlags::FIXED_FILES, fixed_files: 4, ..Caps::NONE };
  let backend = ScriptedBackend::new().with_caps(caps);
  let lio = Lio::new_with_backend(Checked::new(backend.clone()), 8).unwrap();

  let open_fixed = || {
    let mut fut =
      core::pin::pin!(mock_socket(true).with_lio(&lio).into_future());
    let waker = core::task::Waker::noop();
    let mut cx = core::task::Context::from_waker(waker);
    assert!(fut.as_mut().poll(&mut cx).is_pending());
    let [id] = backend.in_flight()[..] else { panic!("expected socket op") };
    backend.complete_ok(id, 0);
    lio.try_run().unwrap();
    let core::task::Poll::Ready(Ok(h)) = fut.as_mut().poll(&mut cx) else {
      panic!("expected ready fixed handle");
    };
    assert!(h.is_fixed());
    h
  };

  let h_outside = open_fixed();
  assert!(backend.in_flight().is_empty());
  drop(h_outside);
  let [close_outside] = backend.in_flight()[..] else {
    panic!("expected immediate CloseFixed outside poll");
  };
  assert_eq!(backend.op_meta(close_outside).unwrap().mask, OpMask::CLOSE_FIXED);
  backend.complete_ok(close_outside, 0);
  lio.try_run().unwrap();

  struct DropTwoInPoll(Option<Handle>, Option<Handle>, ScriptedBackend);
  impl OpModel for DropTwoInPoll {
    type Item = ();
    fn poll<'a>(&mut self, cx: Cx<'a>) -> Step<'a, ()> {
      drop(self.0.take());
      drop(self.1.take());
      assert!(self.2.in_flight().is_empty());
      Step::Done((), cx)
    }
  }

  let h1 = open_fixed();
  let h2 = open_fixed();
  assert!(backend.in_flight().is_empty());
  let mut drop_fut = core::pin::pin!(
    Io::on(DropTwoInPoll(Some(h1), Some(h2), backend.clone()), lio.clone())
      .into_future()
  );
  let mut cx = core::task::Context::from_waker(core::task::Waker::noop());
  assert_eq!(drop_fut.as_mut().poll(&mut cx), core::task::Poll::Ready(()));
  let ids = backend.in_flight();
  assert_eq!(ids.len(), 2);
  assert_eq!(backend.op_meta(ids[0]).unwrap().mask, OpMask::CLOSE_FIXED);
  assert_eq!(backend.op_meta(ids[1]).unwrap().mask, OpMask::CLOSE_FIXED);
  backend.complete_ok(ids[0], 0);
  backend.complete_ok(ids[1], 0);
  lio.try_run().unwrap();
}
