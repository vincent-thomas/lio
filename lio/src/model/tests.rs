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
use crate::buf::{
  BufResult, BufScratch, InlineScratch, IoBufMut, IoBytes, RecvBuf, Slice,
};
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
    ReadState {
      fd: fd.clone(),
      buf,
      scratch: B::Scratch::new_in(crate::alloc::AllocHandle::global()),
    },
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
    (fd.clone(), Slice::from_offset(buf, pos), InlineScratch::new()),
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
    TwoReadsState::First(
      mock_read(&fd, Vec::<u8>::with_capacity(4)).into_model(),
    ),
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
  for _ in 0..8 {
    if done.get() != 0 {
      break;
    }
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

fn counting_waker(
  wakes: &AtomicUsize,
  clones: &AtomicUsize,
) -> core::task::Waker {
  struct Counters(*const AtomicUsize, *const AtomicUsize);
  static VTABLE: core::task::RawWakerVTable = core::task::RawWakerVTable::new(
    |p| {
      // SAFETY: `p` came from `Rc::into_raw` on `Counters`.
      let c = unsafe { &*(p as *const Counters) };
      // SAFETY: `c.1` points to `clones` for the duration of the test.
      unsafe { &*c.1 }.fetch_add(1, Ordering::SeqCst);
      // SAFETY: `p` is a live `Rc<Counters>` pointer.
      unsafe { Rc::increment_strong_count(p as *const Counters) };
      core::task::RawWaker::new(p, &VTABLE)
    },
    |p| {
      // SAFETY: `wake` consumes one `Rc<Counters>` refcount.
      let rc = unsafe { Rc::from_raw(p as *const Counters) };
      // SAFETY: `rc.0` points to `wakes` for the duration of the test.
      unsafe { &*rc.0 }.fetch_add(1, Ordering::SeqCst);
    },
    |p| {
      // SAFETY: `p` points to a live `Counters`.
      let c = unsafe { &*(p as *const Counters) };
      // SAFETY: `c.0` points to `wakes` for the duration of the test.
      unsafe { &*c.0 }.fetch_add(1, Ordering::SeqCst);
    },
    |p| {
      // SAFETY: `drop` consumes one `Rc<Counters>` refcount.
      unsafe { drop(Rc::from_raw(p as *const Counters)) };
    },
  );
  let raw =
    Rc::into_raw(Rc::new(Counters(wakes as *const _, clones as *const _)));
  // SAFETY: `VTABLE` manages `Rc<Counters>` refcounts and upholds `RawWaker`.
  unsafe {
    core::task::Waker::from_raw(core::task::RawWaker::new(raw.cast(), &VTABLE))
  }
}

#[test]
fn driver_config_debug_global_and_buf_group_lifecycle() {
  let bad_op = Lio::new_with_config(
    ScriptedBackend::new(),
    LioConfig { op_capacity: 0, task_capacity: 2, growable_tasks: false },
    alloc_crate::alloc::Global,
  );
  assert_eq!(bad_op.unwrap_err().kind(), ErrorKind::InvalidInput);
  let bad_task = Lio::new_with_config(
    ScriptedBackend::new(),
    LioConfig { op_capacity: 2, task_capacity: 0, growable_tasks: false },
    alloc_crate::alloc::Global,
  );
  assert_eq!(bad_task.unwrap_err().kind(), ErrorKind::InvalidInput);

  let caps =
    Caps { flags: CapFlags::RECV_MULTI, max_chain_len: 3, ..Caps::NONE };
  let backend = ScriptedBackend::new().with_caps(caps);
  let lio = Lio::new_with_backend(backend.clone(), 4).unwrap();
  assert_eq!(lio.capabilities(), caps);
  assert_eq!(alloc_crate::format!("{:?}", crate::Full(1)), "Full(..)");
  assert_eq!(alloc_crate::format!("{lio:?}"), "Lio");
  assert_eq!(alloc_crate::format!("{:?}", lio.downgrade()), "WeakDriver");

  let lio2 = Lio::new_with_backend(ScriptedBackend::new(), 2).unwrap();
  let g0 = crate::install_global(lio.clone());
  drop(g0);
  assert!(crate::driver::current_global().is_none());
  let g1 = crate::install_global(lio.clone());
  let g2 = crate::install_global(lio2);
  drop(g1);
  assert!(crate::driver::current_global().is_some());
  assert!(crate::uninstall_global().is_some());
  assert!(crate::uninstall_global().is_none());
  drop(g2);

  verify_buf_group_table_edges(&lio);
}

fn verify_buf_group_table_edges(lio: &Lio) {
  assert_eq!(
    lio.unregister_buf_group(9).unwrap_err().kind(),
    ErrorKind::NotFound
  );
  lio.register_buf_group(1, 8, 2).unwrap();
  lio.register_buf_group(2, 4, 1).unwrap();
  assert_eq!(
    lio.register_buf_group(1, 8, 2).unwrap_err().kind(),
    ErrorKind::AlreadyExists
  );
  lio.unregister_buf_group(1).unwrap();
  assert_eq!(
    lio.unregister_buf_group(1).unwrap_err().kind(),
    ErrorKind::NotFound
  );
  let ok_cqe = crate::backend::sys::Cqe {
    id: OpId(0),
    result: Ok(4),
    flags: CqeFlags::HAS_BUF_ID,
    aux: 0,
  };
  let rb = crate::driver::resolve_recv_buf(&lio.inner, 2, ok_cqe).unwrap();
  assert_eq!(rb.len(), 4);
  drop(rb);
  let over_cqe = crate::backend::sys::Cqe {
    id: OpId(0),
    result: Ok(5),
    flags: CqeFlags::HAS_BUF_ID,
    aux: 0,
  };
  assert_eq!(
    crate::driver::resolve_recv_buf(&lio.inner, 2, over_cqe)
      .unwrap_err()
      .kind(),
    ErrorKind::InvalidData
  );
  let bad_id_cqe = crate::backend::sys::Cqe {
    id: OpId(0),
    result: Ok(2),
    flags: CqeFlags::HAS_BUF_ID,
    aux: 1,
  };
  assert_eq!(
    crate::driver::resolve_recv_buf(&lio.inner, 2, bad_id_cqe)
      .unwrap_err()
      .kind(),
    ErrorKind::InvalidData
  );
}

#[test]
fn fixed_table_base_range_ownership_and_failed_target_release() {
  let caps = Caps {
    flags: CapFlags::FIXED_FILES,
    fixed_base: 2,
    fixed_files: 3,
    ..Caps::NONE
  };
  let backend = ScriptedBackend::auto(Ok(7)).with_caps(caps);
  let lio = Lio::new_with_backend(Checked::new(backend), 8).unwrap();

  let mut forced_os = mock_socket(true);
  forced_os.model_mut().set_handle_mode(HandleMode::CreateOs);
  assert!(!lio.block_on(forced_os).unwrap().unwrap().is_fixed());

  let h2 = lio.block_on(mock_socket(true)).unwrap().unwrap();
  let h3 = lio.block_on(mock_socket(true)).unwrap().unwrap();
  let h4 = lio.block_on(mock_socket(true)).unwrap().unwrap();
  assert!(h2.is_fixed());
  assert!(h3.is_fixed());
  assert!(h4.is_fixed());
  assert!(!lio.block_on(mock_socket(true)).unwrap().unwrap().is_fixed());

  for out_of_range in [1usize, 5usize] {
    let adopt = Leaf::new(
      out_of_range,
      |_, _| Ok(SysOp::Nop),
      |_, slot, _, fctx| fctx.adopt_allocated_fixed(slot),
      HandleMode::None,
    );
    let h_ext = lio.block_on(Io::new(adopt)).unwrap();
    drop(h_ext);
    lio.try_run().unwrap();
  }
  assert!(!lio.block_on(mock_socket(true)).unwrap().unwrap().is_fixed());

  drop(h2);
  lio.try_run().unwrap();
  let fail_build = Leaf::new(
    (),
    |(), _| Err(Error::new(ErrorKind::InvalidInput)),
    |cqe, (), _, _| cqe.result,
    HandleMode::CreateAutoFixed,
  );
  assert!(lio.block_on(Io::new(fail_build)).unwrap().is_err());
  let reused = lio.block_on(mock_socket(true)).unwrap().unwrap();
  assert!(reused.is_fixed());
  drop((h3, h4, reused));
}

struct ImmediateSubmitBackend {
  caps: Caps,
  extra_cqe: bool,
}

impl crate::backend::IoBackend for ImmediateSubmitBackend {
  fn init(&mut self, _: usize, _: crate::alloc::AllocHandle) -> Result<()> {
    Ok(())
  }
  fn now(&self) -> crate::time::Instant {
    crate::time::Instant::from_nanos(0)
  }
  fn raw_close(&self) -> RawCloseFn {
    unsafe fn noop(_: RawHandle) {}
    // SAFETY: synthetic handles only.
    unsafe { RawCloseFn::new(noop) }
  }
  fn capabilities(&self) -> Caps {
    self.caps
  }
  fn submit(
    &mut self,
    batch: &[crate::backend::sys::Submission<'_>],
    done: &mut crate::backend::sys::Completions<'_>,
  ) -> Result<()> {
    if self.extra_cqe {
      done.push(crate::backend::sys::Cqe::ok(OpId(99), 0));
    }
    for sub in batch {
      done.push(crate::backend::sys::Cqe::ok(sub.id, 2));
    }
    Ok(())
  }
  fn wait(
    &mut self,
    _: Option<Duration>,
    _: &mut crate::backend::sys::Completions<'_>,
  ) -> Result<()> {
    Ok(())
  }
  fn cancel(&mut self, _: OpId, _: &mut crate::backend::sys::Completions<'_>) {}
}

#[test]
fn direct_submit_fast_path_and_batch_ordering_gates() {
  let fd = Handle::stdin();
  let lio_fast = Lio::new_with_backend(
    ImmediateSubmitBackend { caps: Caps::NONE, extra_cqe: false },
    4,
  )
  .unwrap();
  let got = Rc::new(Cell::new(0usize));
  let g2 = Rc::clone(&got);
  Io::on(
    mock_read(&fd, Vec::<u8>::with_capacity(4)).into_model(),
    lio_fast.clone(),
  )
  .when_done(move |(r, _)| g2.set(r.unwrap()));
  assert_eq!(got.get(), 2);

  let slow_b = ScriptedBackend::new();
  let lio = Lio::new_with_backend(Checked::new(slow_b.clone()), 4).unwrap();
  struct ParkOnce;
  impl OpModel for ParkOnce {
    type Item = ();
    fn poll<'a>(&mut self, mut cx: Cx<'a>) -> Step<'a, ()> {
      let _ = cx.waker();
      Step::Pending(cx.park())
    }
  }
  let pending = Io::on(ParkOnce, lio_fast).when_done(|()| {});
  let dbg = alloc_crate::format!("{pending:?}");
  assert!(dbg.contains("Task"));
  assert!(dbg.contains("generation: 0"));

  let lio_multi_cqe = Lio::new_with_backend(
    ImmediateSubmitBackend { caps: Caps::NONE, extra_cqe: true },
    4,
  )
  .unwrap();
  let (r2, _) = lio_multi_cqe
    .block_on(mock_read(&fd, Vec::<u8>::with_capacity(4)))
    .unwrap();
  assert_eq!(r2.unwrap(), 2);

  type ReadLeaf = Leaf<ReadState<Vec<u8>>, BufResult<usize, Vec<u8>>>;

  struct StageThenDirect(Option<Leaf<(), usize>>, ReadLeaf);
  impl OpModel for StageThenDirect {
    type Item = ();
    fn poll<'a>(&mut self, mut cx: Cx<'a>) -> Step<'a, ()> {
      if let Some(mut first) = self.0.take() {
        let mut d = cx.driver().borrow_mut();
        let task = cx.task_key_in(&mut d);
        let _ = first.try_submit_into_batch(&mut d, task, Link::None, u32::MAX);
      }
      match self.1.poll(cx.reborrow()) {
        Step::Pending(_) => Step::Pending(cx.park()),
        Step::Done(_, _) => Step::Done((), cx),
      }
    }
  }
  let nop =
    Leaf::new((), |(), _| Ok(SysOp::Nop), |_, (), _, _| 0, HandleMode::None);
  let _staged = Io::on(
    StageThenDirect(
      Some(nop),
      mock_read(&fd, Vec::<u8>::with_capacity(2)).into_model(),
    ),
    lio.clone(),
  )
  .when_done(|()| {});
  assert_eq!(slow_b.in_flight(), [OpId(0), OpId(1)]);
  assert_eq!(slow_b.op_meta(OpId(0)).unwrap().mask, OpMask::NOP);
  assert_eq!(slow_b.op_meta(OpId(1)).unwrap().mask, OpMask::READ);
  slow_b.complete_ok(OpId(0), 0);
  slow_b.complete_ok(OpId(1), 1);
  lio.try_run().unwrap();
}

#[test]
fn direct_submit_deferred_and_prequeued_completions_gates() {
  let caps =
    Caps { flags: CapFlags::FIXED_FILES, fixed_files: 1, ..Caps::NONE };
  let backend = ScriptedBackend::auto(Ok(1)).with_caps(caps);
  let lio = Lio::new_with_backend(Checked::new(backend), 4).unwrap();

  struct DropUnusedThenOpen(bool, Leaf<(), Result<Handle>>);
  impl OpModel for DropUnusedThenOpen {
    type Item = bool;
    fn poll<'a>(&mut self, cx: Cx<'a>) -> Step<'a, bool> {
      if !self.0 {
        self.0 = true;
        let unopened = {
          let mut d = cx.driver().borrow_mut();
          let slot = d.fixed.alloc().unwrap();
          Handle::from_fixed_in(slot, false, d.lease.clone(), d.alloc.clone())
        };
        drop(unopened);
      }
      match self.1.poll(cx) {
        Step::Done(res, cx) => Step::Done(res.unwrap().is_fixed(), cx),
        Step::Pending(p) => Step::Pending(p),
      }
    }
  }
  assert!(
    lio
      .block_on(DropUnusedThenOpen(false, mock_socket(true).into_model()))
      .unwrap()
  );

  let b2 = ScriptedBackend::new();
  let lio2 = Lio::new_with_backend(Checked::new(b2.clone()), 4).unwrap();
  let fd = Handle::stdin();
  let _t = mock_read(&fd, Vec::<u8>::with_capacity(2))
    .with_lio(&lio2)
    .when_done(|_| {});
  lio2
    .inner
    .borrow_mut()
    .completions
    .push(crate::backend::sys::Cqe::ok(OpId(0), 1));
  b2.complete_ok(OpId(0), 1);
  let _t2 = mock_read(&fd, Vec::<u8>::with_capacity(2))
    .with_lio(&lio2)
    .when_done(|_| {});
  b2.complete_ok(OpId(1), 1);
  lio2.try_run().unwrap();
}

#[test]
fn soft_cancel_and_multishot_abandon_lifecycle() {
  let caps = Caps { flags: CapFlags::RECV_MULTI, ..Caps::NONE };
  let backend = ScriptedBackend::new().with_caps(caps);
  let lio = Lio::new_with_backend(backend.clone(), 4).unwrap();
  let fd = Handle::stdin();
  let mut wcx = core::task::Context::from_waker(core::task::Waker::noop());

  let mut f1 =
    mock_read(&fd, Vec::<u8>::with_capacity(4)).with_lio(&lio).into_future();
  assert!(core::pin::Pin::new(&mut f1).poll(&mut wcx).is_pending());
  f1.cancel();
  f1.cancel();
  assert_eq!(backend.cancelled(), [OpId(0)]);
  backend.complete_err(OpId(0), Error::cancelled());
  lio.try_run().unwrap();
  let _ = core::pin::Pin::new(&mut f1).poll(&mut wcx);

  let mut f_done =
    mock_read(&fd, Vec::<u8>::with_capacity(4)).with_lio(&lio).into_future();
  assert!(core::pin::Pin::new(&mut f_done).poll(&mut wcx).is_pending());
  backend.complete_ok(OpId(0), 2);
  lio.try_run().unwrap();
  f_done.cancel();
  let core::task::Poll::Ready((r_done, _)) =
    core::pin::Pin::new(&mut f_done).poll(&mut wcx)
  else {
    panic!("expected Ready");
  };
  assert_eq!(r_done.unwrap(), 2);

  let cfg1 =
    LioConfig { op_capacity: 1, task_capacity: 2, growable_tasks: false };
  let b_m = ScriptedBackend::new().with_caps(caps);
  let lio_m = Lio::new_with_config(
    Checked::new(b_m.clone()),
    cfg1,
    alloc_crate::alloc::Global,
  )
  .unwrap();
  lio_m.register_buf_group(1, 8, 2).unwrap();
  let mut items =
    crate::model::IoStream::on(RecvMultiStream(None, fd, 1), lio_m.clone())
      .start();
  {
    let mut nf = core::pin::pin!(items.next());
    assert!(nf.as_mut().poll(&mut wcx).is_pending());
  }
  b_m.complete_provided_buf(OpId(0), 1, b"a", true);
  lio_m.try_run().unwrap();
  drop(items);
  assert_eq!(b_m.cancelled(), [OpId(0)]);
  b_m.complete_provided_buf(OpId(0), 1, b"b", true);
  lio_m.try_run().unwrap();
  assert!(lio_m.is_full());
  assert_eq!(b_m.available_bufs(1).len(), 2);
  b_m.complete_err(OpId(0), Error::cancelled());
  lio_m.try_run().unwrap();
  assert!(!lio_m.is_full());
}

struct CancelCountBackend(ScriptedBackend, Rc<Cell<usize>>);

impl crate::backend::IoBackend for CancelCountBackend {
  fn init(&mut self, c: usize, a: crate::alloc::AllocHandle) -> Result<()> {
    self.0.init(c, a)
  }
  fn now(&self) -> crate::time::Instant {
    self.0.now()
  }
  fn raw_close(&self) -> RawCloseFn {
    self.0.raw_close()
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
  fn cancel(&mut self, id: OpId, d: &mut crate::backend::sys::Completions<'_>) {
    self.1.set(self.1.get() + 1);
    self.0.cancel(id, d);
  }
}

#[test]
fn multishot_ticket_soft_cancel_idempotence_and_post_terminal_ignore() {
  let caps = Caps { flags: CapFlags::RECV_MULTI, ..Caps::NONE };
  let b = ScriptedBackend::new().with_caps(caps);
  let calls = Rc::new(Cell::new(0usize));
  let lio =
    Lio::new_with_backend(CancelCountBackend(b.clone(), Rc::clone(&calls)), 4)
      .unwrap();
  lio.register_buf_group(2, 8, 2).unwrap();

  let spawn_mt = || {
    let mut d = lio.inner.borrow_mut();
    let k = d
      .submit_multi_in_slot(
        (Handle::stdin(), 2u16),
        build_recv_multi,
        RacedCleanup::ReplenishBuf { group: 2 },
        crate::slab::SlabKey::from_u64(u64::MAX),
      )
      .unwrap();
    let _ = d.flush_turn_batch();
    MultiTicket::<(Handle, u16)>::new(k, lio.downgrade())
  };
  let mut mt = spawn_mt();
  mt.cancel();
  mt.cancel();
  assert_eq!(calls.get(), 1);
  drop(mt);
  assert_eq!(calls.get(), 1);
  b.complete_err(OpId(0), Error::cancelled());
  lio.try_run().unwrap();

  let mut mt2 = spawn_mt();
  b.complete_err(OpId(0), Error::new(ErrorKind::BrokenPipe));
  lio.try_run().unwrap();
  mt2.cancel();
  assert_eq!(calls.get(), 1);
  drop(mt2);
}

#[test]
fn timed_wheel_cancel_expiry_and_non_cancelled_error_preservation() {
  let b = ScriptedBackend::new();
  let cfg =
    LioConfig { op_capacity: 2, task_capacity: 4, growable_tasks: false };
  let lio = Lio::new_with_config(
    Checked::new(b.clone()),
    cfg,
    alloc_crate::alloc::Global,
  )
  .unwrap();
  let fd = Handle::stdin();
  let mut wcx = core::task::Context::from_waker(core::task::Waker::noop());

  let mut pre_cancelled =
    mock_read(&fd, Vec::<u8>::with_capacity(2)).timeout(Duration::from_secs(5));
  pre_cancelled.cancel();
  let (r_pre, _) = lio.block_on(pre_cancelled).unwrap();
  assert_eq!(r_pre.unwrap_err().kind(), ErrorKind::Cancelled);

  let mut direct_io = mock_read(&fd, Vec::<u8>::with_capacity(2));
  crate::model::Atomic::cancel(&mut direct_io);
  assert_eq!(
    lio.block_on(direct_io).unwrap().0.unwrap_err().kind(),
    ErrorKind::Cancelled
  );

  let fail_timed = Io::new(Leaf::new(
    (),
    |(), _| Err(Error::new(ErrorKind::InvalidInput)),
    |cqe, (), _, _| cqe.result,
    HandleMode::None,
  ))
  .timeout(Duration::from_secs(5));
  assert_eq!(
    lio.block_on(fail_timed).unwrap().unwrap_err().kind(),
    ErrorKind::InvalidInput
  );

  let mut f_active = mock_read(&fd, Vec::<u8>::with_capacity(2))
    .timeout(Duration::from_secs(5))
    .with_lio(&lio)
    .into_future();
  assert!(core::pin::Pin::new(&mut f_active).poll(&mut wcx).is_pending());
  f_active.cancel();
  f_active.cancel();
  b.complete_err(b.in_flight()[0], Error::cancelled());
  lio.try_run().unwrap();
  let core::task::Poll::Ready((r_act, _)) =
    core::pin::Pin::new(&mut f_active).poll(&mut wcx)
  else {
    panic!("expected Ready");
  };
  assert_eq!(r_act.unwrap_err().kind(), ErrorKind::Cancelled);

  lio.pause_time();
  let mut f_race = mock_read(&fd, Vec::<u8>::with_capacity(2))
    .timeout(Duration::from_millis(5))
    .with_lio(&lio)
    .into_future();
  assert!(core::pin::Pin::new(&mut f_race).poll(&mut wcx).is_pending());
  let id_race = b.in_flight()[0];
  lio.advance_time(Duration::from_millis(10));
  lio.try_run().unwrap();
  f_race.cancel();
  b.complete_err(id_race, Error::cancelled());
  lio.try_run().unwrap();
  let core::task::Poll::Ready((r_race, _)) =
    core::pin::Pin::new(&mut f_race).poll(&mut wcx)
  else {
    panic!("expected Ready");
  };
  assert_eq!(r_race.unwrap_err().kind(), ErrorKind::Cancelled);
}

#[test]
fn timed_wheel_idle_op_slot_exhaustion_and_non_cancel_error() {
  let b = ScriptedBackend::new();
  let cfg =
    LioConfig { op_capacity: 2, task_capacity: 4, growable_tasks: false };
  let lio = Lio::new_with_config(
    Checked::new(b.clone()),
    cfg,
    alloc_crate::alloc::Global,
  )
  .unwrap();
  let fd = Handle::stdin();
  let mut wcx = core::task::Context::from_waker(core::task::Waker::noop());
  lio.pause_time();

  let _hold = mock_read(&fd, Vec::<u8>::with_capacity(2))
    .with_lio(&lio)
    .when_done(|_| {});
  let hold_id = b.in_flight()[0];
  let mut f_parked = mock_read(&fd, Vec::<u8>::with_capacity(2))
    .timeout(Duration::from_millis(5))
    .with_lio(&lio)
    .into_future();
  assert!(core::pin::Pin::new(&mut f_parked).poll(&mut wcx).is_pending());
  lio.advance_time(Duration::from_millis(10));
  lio.try_run().unwrap();
  let core::task::Poll::Ready((r_idle_exp, _)) =
    core::pin::Pin::new(&mut f_parked).poll(&mut wcx)
  else {
    panic!("expected TimedOut while Leaf was Idle");
  };
  assert_eq!(r_idle_exp.unwrap_err().kind(), ErrorKind::TimedOut);
  b.complete_ok(hold_id, 1);
  lio.try_run().unwrap();

  let mut f_err = mock_read(&fd, Vec::<u8>::with_capacity(2))
    .timeout(Duration::from_millis(5))
    .with_lio(&lio)
    .into_future();
  assert!(core::pin::Pin::new(&mut f_err).poll(&mut wcx).is_pending());
  let id_err = b.in_flight()[0];
  lio.advance_time(Duration::from_millis(10));
  lio.try_run().unwrap();
  assert!(core::pin::Pin::new(&mut f_err).poll(&mut wcx).is_pending());
  b.complete_err(id_err, Error::new(ErrorKind::BrokenPipe));
  lio.try_run().unwrap();
  let core::task::Poll::Ready((r_err, _)) =
    core::pin::Pin::new(&mut f_err).poll(&mut wcx)
  else {
    panic!("expected BrokenPipe");
  };
  assert_eq!(r_err.unwrap_err().kind(), ErrorKind::BrokenPipe);
}

#[test]
fn linked_timeout_backpressure_cancel_and_task_rebind() {
  let caps = Caps {
    flags: CapFlags::LINKED_SQES,
    max_chain_len: 4,
    chain_ops: OpMask::READ | OpMask::LINK_TIMEOUT,
    ..Caps::NONE
  };
  let b = ScriptedBackend::new().with_caps(caps);
  let cfg =
    LioConfig { op_capacity: 2, task_capacity: 4, growable_tasks: false };
  let lio = Lio::new_with_config(
    Checked::new(b.clone()),
    cfg,
    alloc_crate::alloc::Global,
  )
  .unwrap();
  let fd = Handle::stdin();
  let mut wcx = core::task::Context::from_waker(core::task::Waker::noop());

  let _hold = mock_read(&fd, Vec::<u8>::with_capacity(2))
    .with_lio(&lio)
    .when_done(|_| {});
  let mut f_wait = mock_read(&fd, Vec::<u8>::with_capacity(2))
    .timeout(Duration::from_secs(5))
    .with_lio(&lio)
    .into_future();
  assert!(core::pin::Pin::new(&mut f_wait).poll(&mut wcx).is_pending());
  assert_eq!(b.in_flight().len(), 1);
  b.complete_ok(OpId(0), 1);
  lio.try_run().unwrap();
  assert!(core::pin::Pin::new(&mut f_wait).poll(&mut wcx).is_pending());
  assert_eq!(b.in_flight().len(), 2);
  f_wait.cancel();
  for id in b.in_flight() {
    b.complete_err(id, Error::cancelled());
  }
  lio.try_run().unwrap();
  let core::task::Poll::Ready((r_can, _)) =
    core::pin::Pin::new(&mut f_wait).poll(&mut wcx)
  else {
    panic!("expected Cancelled");
  };
  assert_eq!(r_can.unwrap_err().kind(), ErrorKind::Cancelled);

  let mut f_both_can = mock_read(&fd, Vec::<u8>::with_capacity(2))
    .timeout(Duration::from_secs(5))
    .with_lio(&lio)
    .into_future();
  assert!(core::pin::Pin::new(&mut f_both_can).poll(&mut wcx).is_pending());
  for id in b.in_flight() {
    b.complete_err(id, Error::cancelled());
  }
  lio.try_run().unwrap();
  let core::task::Poll::Ready((r_both, _)) =
    core::pin::Pin::new(&mut f_both_can).poll(&mut wcx)
  else {
    panic!("expected Cancelled when LinkTimeout also cancelled");
  };
  assert_eq!(r_both.unwrap_err().kind(), ErrorKind::Cancelled);
}

#[test]
fn linked_timeout_rebinds_primary_ticket_across_tasks() {
  let caps = Caps {
    flags: CapFlags::LINKED_SQES,
    max_chain_len: 4,
    chain_ops: OpMask::READ | OpMask::LINK_TIMEOUT,
    ..Caps::NONE
  };
  let b = ScriptedBackend::new().with_caps(caps);
  let lio = Lio::new_with_backend(Checked::new(b.clone()), 8).unwrap();
  let fd = Handle::stdin();
  let mut wcx = core::task::Context::from_waker(core::task::Waker::noop());

  let mut timed_model = mock_read(&fd, Vec::<u8>::with_capacity(4))
    .timeout(Duration::from_secs(5))
    .into_model();
  {
    let mut fut1 = Io::on(&mut timed_model, lio.clone()).into_future();
    assert!(core::pin::Pin::new(&mut fut1).poll(&mut wcx).is_pending());
  }
  let [read_id, tmo_id] = b.in_flight()[..] else { panic!("expected 2 ops") };
  let _occupy_slot0 = mock_read(&fd, Vec::<u8>::with_capacity(2))
    .with_lio(&lio)
    .when_done(|_| {});
  let wakes = AtomicUsize::new(0);
  let clones = AtomicUsize::new(0);
  let w2 = counting_waker(&wakes, &clones);
  let mut cx2 = core::task::Context::from_waker(&w2);
  let mut fut2 = Io::on(&mut timed_model, lio.clone()).into_future();
  assert!(core::pin::Pin::new(&mut fut2).poll(&mut cx2).is_pending());

  b.complete_ok(read_id, 3);
  lio.try_run().unwrap();
  assert_eq!(wakes.load(Ordering::SeqCst), 1);
  b.complete_err(tmo_id, Error::cancelled());
  lio.try_run().unwrap();
  let core::task::Poll::Ready((res, _)) =
    core::pin::Pin::new(&mut fut2).poll(&mut cx2)
  else {
    panic!("expected Ready");
  };
  assert_eq!(res.unwrap(), 3);
}

#[test]
fn timer_ticket_cancel_active_idempotent_and_post_fire() {
  struct RawTimer(Rc<core::cell::RefCell<Option<super::TimerTicket>>>);
  impl OpModel for RawTimer {
    type Item = Result<()>;
    fn poll<'a>(&mut self, mut cx: Cx<'a>) -> Step<'a, Result<()>> {
      if self.0.borrow().is_none() {
        *self.0.borrow_mut() = cx.sleep(Duration::from_millis(10));
      }
      self.0.borrow_mut().as_mut().unwrap().poll(cx)
    }
  }

  let lio = Lio::new_with_backend(ScriptedBackend::new(), 4).unwrap();
  lio.pause_time();
  let wakes = AtomicUsize::new(0);
  let clones = AtomicUsize::new(0);
  let w = counting_waker(&wakes, &clones);
  let mut cx = core::task::Context::from_waker(&w);

  let holder = Rc::new(core::cell::RefCell::new(None));
  let mut f1 = core::pin::pin!(
    Io::on(RawTimer(Rc::clone(&holder)), lio.clone()).into_future()
  );
  assert!(f1.as_mut().poll(&mut cx).is_pending());
  holder.borrow_mut().as_mut().unwrap().cancel();
  assert_eq!(wakes.load(Ordering::SeqCst), 1);
  holder.borrow_mut().as_mut().unwrap().cancel();
  assert_eq!(wakes.load(Ordering::SeqCst), 1);
  let core::task::Poll::Ready(res1) = f1.as_mut().poll(&mut cx) else {
    panic!("expected Ready after TimerTicket::cancel");
  };
  assert_eq!(res1.unwrap_err().kind(), ErrorKind::Cancelled);

  struct HoldFiredTimer(
    u8,
    Rc<core::cell::RefCell<Option<super::TimerTicket>>>,
  );
  impl OpModel for HoldFiredTimer {
    type Item = Result<()>;
    fn poll<'a>(&mut self, mut cx: Cx<'a>) -> Step<'a, Result<()>> {
      self.0 += 1;
      if self.0 == 1 {
        *self.1.borrow_mut() = cx.sleep(Duration::from_millis(10));
        return Step::Pending(cx.park());
      }
      if self.0 == 2 {
        let _ = cx.waker();
        return Step::Pending(cx.park());
      }
      self.1.borrow_mut().as_mut().unwrap().poll(cx)
    }
  }
  wakes.store(0, Ordering::SeqCst);
  let holder2 = Rc::new(core::cell::RefCell::new(None));
  let mut f2 = core::pin::pin!(
    Io::on(HoldFiredTimer(0, Rc::clone(&holder2)), lio.clone()).into_future()
  );
  assert!(f2.as_mut().poll(&mut cx).is_pending());
  lio.advance_time(Duration::from_millis(20));
  lio.try_run().unwrap();
  assert_eq!(wakes.load(Ordering::SeqCst), 1);
  assert!(f2.as_mut().poll(&mut cx).is_pending());
  holder2.borrow_mut().as_mut().unwrap().cancel();
  assert_eq!(wakes.load(Ordering::SeqCst), 1);
  assert_eq!(f2.as_mut().poll(&mut cx), core::task::Poll::Ready(Ok(())));
}

#[test]
fn drive_counts_fairness_inline_budget_and_waker_dedup() {
  struct Spin(usize, Rc<Cell<usize>>);
  impl OpModel for Spin {
    type Item = usize;
    fn poll<'a>(&mut self, mut cx: Cx<'a>) -> Step<'a, usize> {
      let cur = self.1.get() + 1;
      self.1.set(cur);
      if cur < self.0 {
        let w = cx.waker();
        w.wake_by_ref();
        assert!(alloc_crate::format!("{w:?}").contains("LocalWaker"));
        return Step::Pending(cx.park());
      }
      Step::Done(cur, cx)
    }
  }

  let cfg =
    LioConfig { op_capacity: 4, task_capacity: 2, growable_tasks: false };
  let lio = Lio::new_with_config(
    ScriptedBackend::new(),
    cfg,
    alloc_crate::alloc::Global,
  )
  .unwrap();
  let polls = Rc::new(Cell::new(0));
  let t_spin =
    Io::on(Spin(200, Rc::clone(&polls)), lio.clone()).when_done(|_| {});
  assert_eq!(polls.get(), 64);
  assert_eq!(lio.step_ready_and_wakers(), 12);
  assert_eq!(polls.get(), 76);
  assert_eq!(lio.try_run().unwrap(), 24);
  assert_eq!(polls.get(), 100);
  assert!(t_spin.cancel());

  let ext_polls = Rc::new(Cell::new(0));
  let wakes = AtomicUsize::new(0);
  let clones = AtomicUsize::new(0);
  let waker = counting_waker(&wakes, &clones);
  let mut ecx = core::task::Context::from_waker(&waker);
  let mut efut = core::pin::pin!(
    Io::on(Spin(66, Rc::clone(&ext_polls)), lio.clone()).into_future()
  );
  assert!(efut.as_mut().poll(&mut ecx).is_pending());
  assert_eq!(ext_polls.get(), 64);
  assert_eq!(wakes.load(Ordering::SeqCst), 1);
  assert_eq!(lio.run().unwrap(), 0);
  assert_eq!(efut.as_mut().poll(&mut ecx), core::task::Poll::Ready(66));
}

#[test]
fn drive_return_arithmetic_waker_chaining_and_will_wake_dedup() {
  let b = ScriptedBackend::new();
  let lio = Lio::new_with_backend(Checked::new(b.clone()), 8).unwrap();
  let fd = Handle::stdin();
  lio.pause_time();

  let wakes_a = AtomicUsize::new(0);
  let clones_a = AtomicUsize::new(0);
  let wa = counting_waker(&wakes_a, &clones_a);
  let mut cxa = core::task::Context::from_waker(&wa);
  let mut fut = core::pin::pin!(
    mock_read(&fd, Vec::<u8>::with_capacity(4)).with_lio(&lio).into_future()
  );
  assert!(fut.as_mut().poll(&mut cxa).is_pending());
  assert_eq!(clones_a.load(Ordering::SeqCst), 1);
  assert!(fut.as_mut().poll(&mut cxa).is_pending());
  assert_eq!(clones_a.load(Ordering::SeqCst), 1);

  let wakes_b = AtomicUsize::new(0);
  let clones_b = AtomicUsize::new(0);
  let wb = counting_waker(&wakes_b, &clones_b);
  let mut cxb = core::task::Context::from_waker(&wb);
  assert!(fut.as_mut().poll(&mut cxb).is_pending());
  assert_eq!(clones_b.load(Ordering::SeqCst), 1);

  let _s1 = crate::api::sleep(Duration::from_millis(5))
    .with_lio(&lio)
    .when_done(|_| {});
  let _s2 = crate::api::sleep(Duration::from_millis(5))
    .with_lio(&lio)
    .when_done(|_| {});
  b.complete_ok(OpId(0), 2);
  lio.advance_time(Duration::from_millis(10));
  assert_eq!(lio.try_run().unwrap(), 6);
  assert_eq!(wakes_a.load(Ordering::SeqCst), 0);
  assert_eq!(wakes_b.load(Ordering::SeqCst), 1);
}

struct HybridBackend {
  wait_cqe: Option<OpId>,
  piggyback_on_submit: Option<OpId>,
}

impl crate::backend::IoBackend for HybridBackend {
  fn init(&mut self, _: usize, _: crate::alloc::AllocHandle) -> Result<()> {
    Ok(())
  }
  fn now(&self) -> crate::time::Instant {
    crate::time::Instant::from_nanos(0)
  }
  fn raw_close(&self) -> RawCloseFn {
    unsafe fn noop(_: RawHandle) {}
    // SAFETY: synthetic handles only.
    unsafe { RawCloseFn::new(noop) }
  }
  fn capabilities(&self) -> Caps {
    Caps::NONE
  }
  fn submit(
    &mut self,
    batch: &[crate::backend::sys::Submission<'_>],
    done: &mut crate::backend::sys::Completions<'_>,
  ) -> Result<()> {
    for sub in batch {
      if self.wait_cqe == Some(sub.id) {
        continue;
      }
      if let Some(extra) = self.piggyback_on_submit.take() {
        done.push(crate::backend::sys::Cqe::ok(extra, 1));
      }
      done.push(crate::backend::sys::Cqe::ok(sub.id, 1));
    }
    Ok(())
  }
  fn wait(
    &mut self,
    _: Option<Duration>,
    done: &mut crate::backend::sys::Completions<'_>,
  ) -> Result<()> {
    if let Some(id) = self.wait_cqe.take() {
      done.push(crate::backend::sys::Cqe::ok(id, 1));
    }
    Ok(())
  }
  fn cancel(&mut self, _: OpId, _: &mut crate::backend::sys::Completions<'_>) {}
}

#[test]
fn drive_ready_fast_path_and_chained_pending_wakers() {
  let lio = Lio::new_with_backend(
    HybridBackend {
      wait_cqe: Some(OpId(0)),
      piggyback_on_submit: Some(OpId(0)),
    },
    8,
  )
  .unwrap();
  let wakes = AtomicUsize::new(0);
  let clones = AtomicUsize::new(0);
  let w = counting_waker(&wakes, &clones);
  let mut ecx = core::task::Context::from_waker(&w);
  let fd = Handle::stdin();
  let mut ef = core::pin::pin!(
    mock_read(&fd, Vec::<u8>::with_capacity(2)).with_lio(&lio).into_future()
  );
  assert!(ef.as_mut().poll(&mut ecx).is_pending());
  {
    let mut d = lio.inner.borrow_mut();
    let mut nop =
      Leaf::new((), |(), _| Ok(SysOp::Nop), |_, (), _, _| 0, HandleMode::None);
    let _ = nop.try_submit_into_batch(
      &mut d,
      crate::slab::SlabKey::from_u64(u64::MAX),
      Link::None,
      u32::MAX,
    );
  }
  assert_eq!(lio.try_run().unwrap(), 3);
  assert_eq!(wakes.load(Ordering::SeqCst), 1);

  verify_hybrid_drive_counts();
}

fn verify_hybrid_drive_counts() {
  let lio_post_wait = Lio::new_with_backend(
    HybridBackend { wait_cqe: Some(OpId(0)), piggyback_on_submit: None },
    8,
  )
  .unwrap();
  type ReadLeaf = Leaf<ReadState<Vec<u8>>, BufResult<usize, Vec<u8>>>;
  struct WaitThenStage(Option<ReadLeaf>);
  impl OpModel for WaitThenStage {
    type Item = ();
    fn poll<'a>(&mut self, mut cx: Cx<'a>) -> Step<'a, ()> {
      if let Some(op) = &mut self.0 {
        let _ = crate::ready!(cx, *op);
        self.0 = None;
        let mut d = cx.driver().borrow_mut();
        let task = cx.task_key_in(&mut d);
        let mut nop = Leaf::new(
          (),
          |(), _| Ok(SysOp::Nop),
          |_, (), _, _| 0,
          HandleMode::None,
        );
        let _ = nop.try_submit_into_batch(&mut d, task, Link::None, u32::MAX);
      }
      Step::Done((), cx)
    }
  }
  let fd = Handle::stdin();
  let _w = Io::on(
    WaitThenStage(Some(
      mock_read(&fd, Vec::<u8>::with_capacity(2)).into_model(),
    )),
    lio_post_wait.clone(),
  )
  .when_done(|()| {});
  assert_eq!(lio_post_wait.try_run().unwrap(), 3);

  verify_fast_chain_drive_counts();
}

fn verify_fast_chain_drive_counts() {
  let lio_fast = Lio::new_with_backend(
    ImmediateSubmitBackend { caps: Caps::NONE, extra_cqe: false },
    8,
  )
  .unwrap();
  let holder = Rc::new(core::cell::RefCell::new(None));
  struct ChainTwo(u8, Rc<core::cell::RefCell<Option<LocalWaker>>>);
  impl OpModel for ChainTwo {
    type Item = ();
    fn poll<'a>(&mut self, mut cx: Cx<'a>) -> Step<'a, ()> {
      self.0 += 1;
      if self.0 == 1 {
        *self.1.borrow_mut() = Some(cx.waker());
        return Step::Pending(cx.park());
      }
      let mut d = cx.driver().borrow_mut();
      let task = cx.task_key_in(&mut d);
      let mut nop = Leaf::new(
        (),
        |(), _| Ok(SysOp::Nop),
        |_, (), _, _| 0,
        HandleMode::None,
      );
      let _ = nop.try_submit_into_batch(&mut d, task, Link::None, u32::MAX);
      if self.0 == 2 {
        return Step::Pending(cx.park());
      }
      Step::Done((), cx)
    }
  }
  let _c = Io::on(ChainTwo(0, Rc::clone(&holder)), lio_fast.clone())
    .when_done(|()| {});
  holder.borrow().as_ref().unwrap().wake_by_ref();
  assert_eq!(lio_fast.try_run().unwrap(), 4);

  let wakes = AtomicUsize::new(0);
  let clones = AtomicUsize::new(0);
  let w1 = counting_waker(&wakes, &clones);
  let w2 = counting_waker(&wakes, &clones);
  {
    let mut d = lio_fast.inner.borrow_mut();
    d.tasks.pending_wakers.push_back(w1);
    d.tasks.pending_wakers.push_back(w2);
  }
  assert_eq!(lio_fast.step_ready_and_wakers(), 2);
  assert_eq!(wakes.load(Ordering::SeqCst), 2);
}

#[test]
fn cap_waiter_next_future_drop_step_helpers_and_channels() {
  let b = ScriptedBackend::new();
  let cfg =
    LioConfig { op_capacity: 4, task_capacity: 1, growable_tasks: false };
  let lio = Lio::new_with_config(
    Checked::new(b.clone()),
    cfg,
    alloc_crate::alloc::Global,
  )
  .unwrap();
  let fd = Handle::stdin();

  struct NeverStream;
  impl OpStream for NeverStream {
    type Item = u8;
    fn poll_next<'a>(&mut self, mut cx: Cx<'a>) -> Next<'a, u8> {
      let _ = cx.waker();
      Next::Pending(cx.park())
    }
  }
  let mut stream = crate::model::IoStream::on(NeverStream, lio.clone());
  {
    let mut nf = core::pin::pin!(stream.next());
    let mut ncx = core::task::Context::from_waker(core::task::Waker::noop());
    assert!(nf.as_mut().poll(&mut ncx).is_pending());
    assert!(lio.is_full());
  }
  assert!(!lio.is_full());

  let task = mock_read(&fd, Vec::<u8>::with_capacity(2))
    .with_lio(&lio)
    .when_done(|_| {});
  assert!(!task.is_finished());
  let wakes = AtomicUsize::new(0);
  let clones = AtomicUsize::new(0);
  let cap_w = counting_waker(&wakes, &clones);
  let mut cap_cx = core::task::Context::from_waker(&cap_w);
  let mut blocked_fut = core::pin::pin!(
    mock_read(&fd, Vec::<u8>::with_capacity(2)).with_lio(&lio).into_future()
  );
  assert!(blocked_fut.as_mut().poll(&mut cap_cx).is_pending());
  b.complete_ok(OpId(0), 1);
  lio.try_run().unwrap();
  assert!(task.is_finished());
  assert_eq!(wakes.load(Ordering::SeqCst), 1);

  lio.pause_time();
  lio.advance_time(Duration::from_secs(3));
  struct CheckStep;
  impl OpModel for CheckStep {
    type Item = crate::time::Instant;
    fn poll<'a>(&mut self, mut cx: Cx<'a>) -> Step<'a, crate::time::Instant> {
      let p: Step<'_, i32> = Step::Pending(cx.reborrow().park());
      assert!(p.is_pending());
      assert!(!p.is_done());
      let p_mapped = p.map(|x| x + 1);
      assert!(p_mapped.is_pending());
      let now = cx.now();
      let d = Step::Done(4i32, cx).map(|v| {
        assert_eq!(v, 4);
        now
      });
      assert!(d.is_done());
      assert!(!d.is_pending());
      d
    }
  }
  let sampled = lio.block_on(CheckStep).unwrap();
  assert!(sampled >= crate::time::Instant::from_nanos(3_000_000_000));
}

#[test]
fn receiver_timeouts_self_cancel_batch_offset_and_unwind_guards() {
  let auto_lio =
    Lio::new_with_backend(ScriptedBackend::auto(Ok(2)), 4).unwrap();
  let fd = Handle::stdin();
  let lrx = mock_read(&fd, Vec::<u8>::with_capacity(4))
    .with_lio(&auto_lio)
    .send_local();
  auto_lio.try_run().unwrap();
  assert_eq!(lrx.try_recv().unwrap().0.unwrap(), 2);

  let mut mpsc_ok =
    mock_read(&fd, Vec::<u8>::with_capacity(4)).with_lio(&auto_lio).send();
  auto_lio.try_run().unwrap();
  assert_eq!(
    mpsc_ok.recv_timeout(Duration::from_millis(20)).unwrap().0.unwrap(),
    2
  );

  let slow_b = ScriptedBackend::new();
  let slow_lio = Lio::new_with_backend(slow_b.clone(), 8).unwrap();
  let _slot0 = mock_read(&fd, Vec::<u8>::with_capacity(2))
    .with_lio(&slow_lio)
    .when_done(|_| {});
  let batch_rx = crate::sync::batch((
    mock_read(&fd, Vec::<u8>::with_capacity(2)),
    mock_read(&fd, Vec::<u8>::with_capacity(2)),
  ))
  .with_lio(&slow_lio)
  .send_local();
  slow_b.complete_ok(OpId(1), 1);
  slow_b.complete_ok(OpId(2), 2);
  let ((r1, _), (r2, _)) = batch_rx.recv().unwrap();
  assert_eq!((r1.unwrap(), r2.unwrap()), (1, 2));

  #[cfg(not(target_arch = "wasm32"))]
  {
    let mut mpsc_tmo =
      mock_read(&fd, Vec::<u8>::with_capacity(2)).with_lio(&slow_lio).send();
    assert!(mpsc_tmo.recv_timeout(Duration::from_millis(2)).is_none());
    drop(slow_lio);
    let t0 = std::time::Instant::now();
    assert!(mpsc_tmo.recv_timeout(Duration::from_millis(12)).is_none());
    assert!(t0.elapsed() >= Duration::from_millis(10));
  }

  verify_self_cancel();
}

fn verify_self_cancel() {
  let cfg =
    LioConfig { op_capacity: 4, task_capacity: 1, growable_tasks: false };
  let lio = Lio::new_with_config(
    ScriptedBackend::new(),
    cfg,
    alloc_crate::alloc::Global,
  )
  .unwrap();

  let slot_task: Rc<core::cell::RefCell<Option<crate::Task>>> =
    Rc::new(core::cell::RefCell::new(None));
  let slot_waker: Rc<core::cell::RefCell<Option<LocalWaker>>> =
    Rc::new(core::cell::RefCell::new(None));
  struct SelfCancel(
    bool,
    Rc<core::cell::RefCell<Option<crate::Task>>>,
    Rc<core::cell::RefCell<Option<LocalWaker>>>,
  );
  impl OpModel for SelfCancel {
    type Item = ();
    fn poll<'a>(&mut self, mut cx: Cx<'a>) -> Step<'a, ()> {
      if !self.0 {
        self.0 = true;
        *self.2.borrow_mut() = Some(cx.waker());
        return Step::Pending(cx.park());
      }
      assert!(self.1.borrow().as_ref().unwrap().cancel());
      Step::Pending(cx.park())
    }
  }
  let t = Io::on(
    SelfCancel(false, Rc::clone(&slot_task), Rc::clone(&slot_waker)),
    lio.clone(),
  )
  .when_done(|()| {});
  *slot_task.borrow_mut() = Some(t.clone());
  slot_waker.borrow().as_ref().unwrap().wake_by_ref();
  lio.try_run().unwrap();
  assert!(t.is_finished());
  assert!(!lio.is_full());

  let after = Rc::new(Cell::new(false));
  let a2 = Rc::clone(&after);
  struct ParkThenWake(bool, Rc<core::cell::RefCell<Option<LocalWaker>>>);
  impl OpModel for ParkThenWake {
    type Item = ();
    fn poll<'a>(&mut self, mut cx: Cx<'a>) -> Step<'a, ()> {
      if !self.0 {
        self.0 = true;
        *self.1.borrow_mut() = Some(cx.waker());
        return Step::Pending(cx.park());
      }
      Step::Done((), cx)
    }
  }
  let w_slot = Rc::new(core::cell::RefCell::new(None));
  let _t2 = Io::on(ParkThenWake(false, Rc::clone(&w_slot)), lio.clone())
    .when_done(move |()| a2.set(true));
  w_slot.borrow().as_ref().unwrap().wake_by_ref();
  lio.try_run().unwrap();
  assert!(after.get());
}

#[test]
#[cfg_attr(not(panic = "unwind"), ignore = "catches a panic")]
fn poll_unwind_guards_release_reserved_and_active_task_slots() {
  let cfg =
    LioConfig { op_capacity: 4, task_capacity: 1, growable_tasks: false };
  let lio = Lio::new_with_config(
    ScriptedBackend::new(),
    cfg,
    alloc_crate::alloc::Global,
  )
  .unwrap();

  struct Bomb(bool);
  impl OpModel for Bomb {
    type Item = ();
    fn poll<'a>(&mut self, mut cx: Cx<'a>) -> Step<'a, ()> {
      if self.0 {
        let _ = cx.waker();
      }
      panic!("poll boom");
    }
  }

  for mat in [false, true] {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
      let _ = Io::on(Bomb(mat), lio.clone()).when_done(|()| {});
    }));
    assert!(!lio.is_full());
  }

  let holder = Rc::new(core::cell::RefCell::new(None));
  struct ManagedBoom(bool, Rc<core::cell::RefCell<Option<LocalWaker>>>);
  impl OpModel for ManagedBoom {
    type Item = ();
    fn poll<'a>(&mut self, mut cx: Cx<'a>) -> Step<'a, ()> {
      if !self.0 {
        self.0 = true;
        *self.1.borrow_mut() = Some(cx.waker());
        return Step::Pending(cx.park());
      }
      panic!("managed boom");
    }
  }
  let _tb = Io::on(ManagedBoom(false, Rc::clone(&holder)), lio.clone())
    .when_done(|()| {});
  holder.borrow().as_ref().unwrap().wake_by_ref();
  let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
    let _ = lio.try_run();
  }));
  assert!(!lio.is_full());

  let mut wcx = core::task::Context::from_waker(core::task::Waker::noop());
  let mut ef1 = Io::on(Bomb(false), lio.clone()).into_future();
  let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
    let _ = core::pin::Pin::new(&mut ef1).poll(&mut wcx);
  }));
  assert!(!lio.is_full());

  let mut ef2 =
    Io::on(ManagedBoom(false, Rc::clone(&holder)), lio.clone()).into_future();
  assert!(core::pin::Pin::new(&mut ef2).poll(&mut wcx).is_pending());
  let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
    let _ = core::pin::Pin::new(&mut ef2).poll(&mut wcx);
  }));
  drop(ef2);
  assert!(!lio.is_full());
}
