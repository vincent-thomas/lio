#![allow(
  clippy::unwrap_used,
  clippy::expect_used,
  clippy::too_many_lines,
  clippy::items_after_statements
)]

extern crate alloc;

use alloc::alloc::Global;
use alloc::rc::Rc;
use alloc::vec;
use alloc::vec::Vec;
use core::alloc::{AllocError, Allocator, Layout};
use core::cell::{Cell, RefCell};
use core::ptr::NonNull;
use core::time::Duration;
use proptest::prelude::*;

use lio_core::alloc::{AllocHandle, StaticAlloc};
use lio_core::api::{self, FileMode, OpenFlags};
use lio_core::backend::testing::ScriptedBackend;
use lio_core::backend::{
  CapFlags, Caps, Checked, Completions, Cqe, CqeFlags, IoBackend, OpId,
  RawCloseFn, RawHandle, Submission,
};
use lio_core::buf::{IoBufMut, SliceMut};
use lio_core::model::{Cx, Next, OpModel, OpStream, Step};
use lio_core::sync::{Group, batch};
use lio_core::time::{Clock, Instant};
use lio_core::{
  DirHandle, Error, ErrorKind, Handle, Io, Lio, LioConfig, Result,
};

static GLOBAL: StaticAlloc<Global> = StaticAlloc::new(Global);

struct CountingAlloc {
  live: Rc<Cell<usize>>,
}

impl CountingAlloc {
  fn new() -> (Self, Rc<Cell<usize>>) {
    let live = Rc::new(Cell::new(0));
    (Self { live: Rc::clone(&live) }, live)
  }
}

// SAFETY: forwards directly to `Global` while counting live allocations.
unsafe impl Allocator for CountingAlloc {
  fn allocate(
    &self,
    layout: Layout,
  ) -> core::result::Result<NonNull<[u8]>, AllocError> {
    let ptr = Global.allocate(layout)?;
    self.live.set(self.live.get() + 1);
    Ok(ptr)
  }

  unsafe fn deallocate(&self, ptr: NonNull<u8>, layout: Layout) {
    self.live.set(self.live.get() - 1);
    // SAFETY: delegated to `Global`.
    unsafe { Global.deallocate(ptr, layout) };
  }
}

#[derive(Clone)]
struct FaultBackend {
  inner: Rc<RefCell<FaultState>>,
}

struct FaultState {
  in_flight: Vec<OpId>,
  fail_next_submit: Option<ErrorKind>,
  complete_before_err: Vec<bool>,
  complete_unrelated_before_err: bool,
  now: Instant,
}

impl FaultBackend {
  fn new() -> Self {
    Self {
      inner: Rc::new(RefCell::new(FaultState {
        in_flight: Vec::new(),
        fail_next_submit: None,
        complete_before_err: Vec::new(),
        complete_unrelated_before_err: false,
        now: Instant::ZERO,
      })),
    }
  }
}

impl IoBackend for FaultBackend {
  fn init(&mut self, _cap: usize, _alloc: AllocHandle) -> Result<()> {
    Ok(())
  }

  fn now(&self) -> Instant {
    self.inner.borrow().now
  }

  fn raw_close(&self) -> RawCloseFn {
    RawCloseFn::noop()
  }

  fn submit(
    &mut self,
    batch: &[Submission<'_>],
    done: &mut Completions<'_>,
  ) -> Result<()> {
    let mut s = self.inner.borrow_mut();
    if let Some(kind) = s.fail_next_submit.take() {
      if s.complete_unrelated_before_err
        && let Some(old_id) = s.in_flight.pop()
      {
        done.push(Cqe::ok(old_id, 0));
      }
      for (i, sub) in batch.iter().enumerate() {
        if s.complete_before_err.get(i).copied().unwrap_or(false) {
          done.push(Cqe::ok(sub.id, 0));
        }
      }
      return Err(Error::new(kind));
    }
    for sub in batch {
      s.in_flight.push(sub.id);
    }
    Ok(())
  }

  fn wait(
    &mut self,
    _timeout: Option<Duration>,
    done: &mut Completions<'_>,
  ) -> Result<()> {
    let mut s = self.inner.borrow_mut();
    for id in s.in_flight.drain(..) {
      done.push(Cqe::ok(id, 0));
    }
    Ok(())
  }

  fn cancel(&mut self, id: OpId, done: &mut Completions<'_>) {
    let mut s = self.inner.borrow_mut();
    if let Some(pos) = s.in_flight.iter().position(|p| *p == id) {
      s.in_flight.swap_remove(pos);
      done.push(Cqe::err(id, Error::cancelled()));
    }
  }
}

proptest! {
  #![proptest_config(ProptestConfig::with_cases(64))]

  // Bugs #16, #17, #18, #19, #20: Clock saturation at u64::MAX / Duration::MAX,
  // TimeManager pause/resume/advance/next_deadline invariants.
  #[test]
  fn prop_clock_schedule_saturation_never_wraps(
    base_tick in prop_oneof![0u64..1_000_000, (u64::MAX - 100)..=u64::MAX],
    secs in prop_oneof![0u64..10_000, (u64::MAX / 1000 - 10)..=u64::MAX],
    nanos in 0u32..1_000_000_000,
  ) {
    let mut clock = Clock::with_capacity_in(4, GLOBAL.handle()).unwrap();
    clock.advance_to(base_tick);
    let dur = Duration::new(secs, nanos);
    clock.schedule(1, dur);
    prop_assert!(clock.contains(1));
    prop_assert!(!clock.is_empty());
    prop_assert!(clock.next_deadline().is_some());
  }

  // Bug #6, #27, New Bug #10: SliceMut & vectored IoBufMut set_init never
  // truncates existing bytes; empty vectored buffers & total_len saturation.
  #[test]
  fn prop_buf_slice_mut_and_vectored_set_init_preserves_bytes(
    init_lens in proptest::collection::vec(0usize..16, 0..6),
    extra_caps in proptest::collection::vec(0usize..16, 0..6),
    write_frac in 0usize..=100,
  ) {
    let n = init_lens.len().min(extra_caps.len());
    let mut bufs: Vec<Vec<u8>> = Vec::with_capacity(n);
    let mut orig_lens = Vec::with_capacity(n);
    for i in 0..n {
      let len = init_lens[i];
      let cap = len + extra_caps[i];
      let mut v = Vec::with_capacity(cap);
      v.resize(len, (i as u8).wrapping_add(1));
      orig_lens.push(len);
      bufs.push(v);
    }
    let total_cap = IoBufMut::total_capacity(&bufs);
    let bytes = total_cap.saturating_mul(write_frac) / 100;
    // SAFETY: `bytes <= total_cap`, and `u8` has no invalid bit patterns.
    unsafe { IoBufMut::set_init(&mut bufs, bytes) };

    let mut rem = bytes;
    for (i, v) in bufs.iter().enumerate() {
      let cap = v.capacity();
      if rem == 0 {
        prop_assert_eq!(v.len(), orig_lens[i]);
      } else {
        let take = rem.min(cap);
        prop_assert_eq!(v.len(), take);
        rem -= take;
      }
    }

    if let Some(first_cap) = bufs.first().map(Vec::capacity).filter(|&c| c > 0) {
      let mut v = Vec::with_capacity(first_cap);
      let init_n = first_cap / 2;
      v.resize(init_n, 0xAA);
      let start = init_n / 2;
      let mut sm = SliceMut::new(v, start, first_cap);
      let write_len = (first_cap - start) / 2;
      // SAFETY: `write_len <= end - start`.
      unsafe { IoBufMut::set_init(&mut sm, write_len) };
      let inner = sm.into_inner();
      prop_assert!(inner.len() >= init_n);
    }
  }

  // Bug #5: Handle refcount & will_close track all clones accurately.
  #[test]
  fn prop_handle_clone_drop_and_will_close(
    ops in proptest::collection::vec(prop_oneof![Just(0u8), Just(1u8)], 1..40),
  ) {
    thread_local! {
      static CLOSED: Cell<usize> = const { Cell::new(0) };
    }
    unsafe fn count_close(_: RawHandle) {
      CLOSED.with(|c| c.set(c.get() + 1));
    }
    CLOSED.with(|c| c.set(0));
    // SAFETY: `count_close` is a valid no-op test close function.
    let close = unsafe { RawCloseFn::new(count_close) };
    // SAFETY: synthetic raw handle paired with `count_close`.
    let h0 = unsafe { Handle::from_raw_in(RawHandle(42), close, GLOBAL.handle()) };
    let mut clones = vec![h0];
    for op in ops {
      if op == 0 && clones.len() < 8 {
        if let Some(h) = clones.first() {
          clones.push(h.clone());
        }
      } else if clones.len() > 1 {
        let h = clones.pop().unwrap();
        prop_assert!(!h.will_close());
        drop(h);
        prop_assert_eq!(CLOSED.with(Cell::get), 0);
      }
      prop_assert_eq!(clones[0].count(), clones.len());
    }
    while clones.len() > 1 {
      let h = clones.pop().unwrap();
      prop_assert!(!h.will_close());
      drop(h);
    }
    let last = clones.pop().unwrap();
    prop_assert!(last.will_close());
    drop(last);
    prop_assert_eq!(CLOSED.with(Cell::get), 1);
  }

  // Bugs #9, #10, #13, #22, #28, New Bug #4: Fault-injected submit errors with
  // partial completions & unrelated in-flight CQE preservation under `Checked`.
  #[test]
  fn prop_driver_submit_error_preserves_unrelated_cqes_and_checked_invariants(
    batch_size in 1usize..5,
    complete_mask in proptest::collection::vec(any::<bool>(), 1..5),
    complete_unrelated in any::<bool>(),
  ) {
    let fault = FaultBackend::new();
    let lio = Lio::new_with_allocator(Checked::new(fault.clone()), 16, GLOBAL.handle()).unwrap();
    let rx_existing = api::nop().with_lio(&lio).send_local();
    lio.try_run().unwrap();

    {
      let mut s = fault.inner.borrow_mut();
      s.fail_next_submit = Some(ErrorKind::Other);
      s.complete_before_err = complete_mask;
      s.complete_unrelated_before_err = complete_unrelated;
    }

    let mut batch_ops = Vec::with_capacity_in(batch_size, GLOBAL.handle());
    for _ in 0..batch_size {
      batch_ops.push(api::nop());
    }
    let rx_batch = batch(batch_ops).with_lio(&lio).send_local();
    let _ = lio.try_run();
    let _ = lio.run_timeout(Duration::ZERO);
    let _ = lio.try_run();

    prop_assert!(rx_existing.try_recv().is_some());
    if let Some(results) = rx_batch.try_recv() {
      prop_assert_eq!(results.len(), batch_size);
    }
  }

  // Bugs #23, #25, #26, #27, New Bugs #3 & #5: Capacity backpressure,
  // `Batch` exceeding op_capacity, `Leaf::timeout` on cap=1 with LINKED_SQES,
  // and cancelling an `op_waiter` task without orphaning waiters behind it.
  #[test]
  fn prop_capacity_backpressure_batch_and_op_waiter_cancel(
    cap in 1usize..4,
    total_ops in 2usize..8,
    cancel_idx in 0usize..4,
  ) {
    prop_assert!(Lio::new_with_allocator(ScriptedBackend::new_in(GLOBAL.handle()), 0, GLOBAL.handle()).is_err());

    let backend = ScriptedBackend::new_in(GLOBAL.handle())
      .with_caps(Caps { flags: CapFlags::LINKED_SQES, ..Caps::NONE });
    let cfg = LioConfig { op_capacity: cap, task_capacity: 32, growable_tasks: false };
    let lio = Lio::new_with_config(Checked::new(backend.clone()), cfg, GLOBAL.handle()).unwrap();

    let mut ops_vec = Vec::with_capacity_in(total_ops, GLOBAL.handle());
    for _ in 0..total_ops {
      ops_vec.push(api::nop());
    }
    let rx_batch = batch(ops_vec).with_lio(&lio).send_local();

    let mut singles = Vec::new();
    for _ in 0..4 {
      singles.push(api::nop().with_lio(&lio).send_local());
    }
    let rx_timed = api::nop().timeout(Duration::from_millis(5)).with_lio(&lio).send_local();

    lio.try_run().unwrap();
    singles.remove(cancel_idx.min(singles.len() - 1));

    for _ in 0..32 {
      for id in backend.in_flight() {
        backend.complete_ok(id, 0);
      }
      lio.run_timeout(Duration::ZERO).unwrap();
      if rx_batch.try_recv().is_some() {
        break;
      }
    }
    let mut timed_done = false;
    let mut singles_done = vec![false; singles.len()];
    lio_core::time::pause(&lio);
    for _ in 0..64 {
      for id in backend.in_flight() {
        backend.complete_ok(id, 0);
      }
      lio_core::time::advance(&lio, Duration::from_millis(10));
      lio.run_timeout(Duration::ZERO).unwrap();
      if !timed_done && rx_timed.try_recv().is_some() {
        timed_done = true;
      }
      for (i, rx) in singles.iter().enumerate() {
        if !singles_done[i] && rx.try_recv().is_some() {
          singles_done[i] = true;
        }
      }
      if timed_done && singles_done.iter().all(|&d| d) {
        break;
      }
    }
    prop_assert!(
      timed_done,
      "timed_done=false, singles_done={singles_done:?}, batch_done={}, in_flight={:?}",
      rx_batch.try_recv().is_some(),
      backend.in_flight()
    );
    prop_assert!(singles_done.iter().all(|&d| d));
  }

  // Bugs #7 & #15: RecvMulti / AcceptMulti spurious cancel rearms, explicit
  // cancel ends without rearming.
  #[test]
  fn prop_accept_multi_spurious_cancel_and_explicit_cancel(
    spurious_cancels in 0usize..4,
    yields_before_cancel in 0usize..3,
  ) {
    let backend = ScriptedBackend::new_in(GLOBAL.handle())
      .with_caps(Caps { flags: CapFlags::ACCEPT_MULTI, ..Caps::NONE });
    let lio = Lio::new_with_allocator(Checked::new(backend.clone()), 8, GLOBAL.handle()).unwrap();
    // SAFETY: synthetic listener handle.
    let listener = unsafe { Handle::from_raw_in(RawHandle(99), RawCloseFn::noop(), GLOBAL.handle()) };
    let seen = Rc::new(RefCell::new(Vec::new()));
    let sink = Rc::clone(&seen);
    let task = api::accept_multi(&listener)
      .with_lio(&lio)
      .for_each(move |item| sink.borrow_mut().push(item));

    lio.try_run().unwrap();
    for _ in 0..spurious_cancels {
      for id in backend.in_flight() {
        backend.complete(id, Err(Error::cancelled()));
      }
      lio.try_run().unwrap();
      prop_assert!(seen.borrow().is_empty());
    }
    for i in 0..yields_before_cancel {
      for id in backend.in_flight() {
        backend.complete_with_flags(id, Ok(100 + i), CqeFlags::MORE, 0);
      }
      lio.try_run().unwrap();
      prop_assert_eq!(seen.borrow().len(), i + 1);
    }
    task.cancel();
    for _ in 0..4 {
      for id in backend.in_flight() {
        backend.complete(id, Err(Error::cancelled()));
      }
      lio.try_run().unwrap();
    }
    prop_assert!(backend.in_flight().is_empty());
  }

  // Bugs #3, #8, #12, #14: Fixed handles close immediately when dropped outside
  // a poll and never leak slots on early errors.
  #[test]
  fn prop_fixed_handle_immediate_close_and_conservation(count in 1usize..6) {
    let backend = ScriptedBackend::new_in(GLOBAL.handle())
      .with_caps(Caps {
        flags: CapFlags::FIXED_FILES,
        fixed_base: 10,
        fixed_files: 8,
        ..Caps::NONE
      });
    let lio = Lio::new_with_allocator(Checked::new(backend.clone()), 16, GLOBAL.handle()).unwrap();

    let mut handles = Vec::new();
    for _ in 0..count {
      let rx = api::openat(&DirHandle::cwd(), "f.txt", OpenFlags::READ, FileMode::empty())
        .with_lio(&lio)
        .send_local();
      lio.try_run().unwrap();
      for id in backend.in_flight() {
        backend.complete_ok(id, 0);
      }
      lio.try_run().unwrap();
      handles.push(rx.try_recv().unwrap().unwrap());
    }
    for h in handles {
      drop(h);
      prop_assert!(!backend.in_flight().is_empty());
      for id in backend.in_flight() {
        backend.complete_ok(id, 0);
      }
      lio.try_run().unwrap();
    }
    prop_assert!(backend.in_flight().is_empty());
  }

  // New Bugs #1, #11 & Group O(1) doubly-linked cancel/drop integrity.
  #[test]
  fn prop_group_reverse_cancel_and_drop_integrity(n in 1usize..32) {
    struct GroupTestModel {
      n: usize,
      group: Group<api::ops::Nop>,
      ids: Vec<lio_core::sync::ChildId>,
      step: u8,
    }
    impl OpModel for GroupTestModel {
      type Item = ();
      fn poll<'a>(&mut self, mut cx: Cx<'a>) -> Step<'a, ()> {
        if self.step == 0 {
          self.step = 1;
          for _ in 0..self.n {
            self.ids.push(self.group.push(&mut cx, api::nop().into_model()));
          }
          match self.group.poll_next(cx) {
            Next::Pending(p) => return Step::Pending(p),
            Next::Item(_, next_cx) | Next::End(next_cx) => {
              return Step::Done((), next_cx);
            }
          }
        }
        // Cancel in reverse order (worst case for singly-linked lists).
        while let Some(id) = self.ids.pop() {
          self.group.cancel(id);
        }
        Step::Done((), cx)
      }
    }

    let backend = ScriptedBackend::new_in(GLOBAL.handle());
    let lio = Lio::new_with_allocator(Checked::new(backend.clone()), n + 8, GLOBAL.handle()).unwrap();
    let rx = Io::new(GroupTestModel { n, group: Group::new(), ids: Vec::new(), step: 0 })
      .with_lio(&lio)
      .send_local();
    lio.try_run().unwrap();
    for id in backend.in_flight() {
      backend.complete_ok(id, 0);
    }
    lio.try_run().unwrap();
    for id in backend.in_flight() {
      backend.complete(id, Err(Error::cancelled()));
    }
    lio.try_run().unwrap();
    prop_assert_eq!(rx.try_recv(), Some(()));
  }
}

// New Bug #1: Cross-driver Group<M> must panic instead of type-confusing UB.
#[test]
#[should_panic(expected = "different Lio driver")]
fn group_cross_driver_poll_panics_instead_of_ub() {
  let lio1 = Lio::new_with_allocator(
    ScriptedBackend::auto_in(Ok(0), GLOBAL.handle()),
    8,
    GLOBAL.handle(),
  )
  .unwrap();
  let lio2 = Lio::new_with_allocator(
    ScriptedBackend::auto_in(Ok(0), GLOBAL.handle()),
    8,
    GLOBAL.handle(),
  )
  .unwrap();

  let shared = Rc::new(RefCell::new(Group::<api::ops::Nop>::new()));
  struct PushShared(Rc<RefCell<Group<api::ops::Nop>>>);
  impl OpModel for PushShared {
    type Item = ();
    fn poll<'a>(&mut self, mut cx: Cx<'a>) -> Step<'a, ()> {
      let _ = self.0.borrow_mut().try_push(&mut cx, api::nop().into_model());
      Step::Done((), cx)
    }
  }
  let _ = Io::new(PushShared(Rc::clone(&shared))).with_lio(&lio1).send_local();
  let _ = Io::new(PushShared(shared)).with_lio(&lio2).send_local();
}

// New Bug #9: DetachedTaskDrop must deallocate heap storage even if task Drop unwinds.
#[test]
fn detached_task_drop_unwind_does_not_leak_heap() {
  struct BigPanicTask(#[allow(dead_code)] [u8; 512]);
  impl Drop for BigPanicTask {
    fn drop(&mut self) {
      panic!("intentional task drop unwind");
    }
  }
  impl OpModel for BigPanicTask {
    type Item = ();
    fn poll<'a>(&mut self, cx: Cx<'a>) -> Step<'a, ()> {
      Step::Pending(cx.park())
    }
  }

  let (alloc, live) = CountingAlloc::new();
  let handle = AllocHandle::new(alloc).unwrap();
  let lio = Lio::new_with_allocator(
    ScriptedBackend::new_in(handle.clone()),
    4,
    handle.clone(),
  )
  .unwrap();
  let task =
    Io::new(BigPanicTask([0u8; 512])).with_lio(&lio).when_done(|()| {});
  let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
    task.cancel();
  }));
  drop(task);
  drop(lio);
  drop(handle);
  assert_eq!(live.get(), 0, "heap block leaked after task drop unwind");
}

struct BufRingAuditState {
  fail_unregister: bool,
  registered: Vec<(u16, *mut u8)>,
  replenished: Vec<(u16, u16, *mut u8)>,
  backend_dropped: bool,
}

#[derive(Clone)]
struct BufRingAuditBackend {
  state: Rc<RefCell<BufRingAuditState>>,
}

impl BufRingAuditBackend {
  fn new() -> Self {
    Self {
      state: Rc::new(RefCell::new(BufRingAuditState {
        fail_unregister: false,
        registered: Vec::new(),
        replenished: Vec::new(),
        backend_dropped: false,
      })),
    }
  }
}

impl Drop for BufRingAuditBackend {
  fn drop(&mut self) {
    self.state.borrow_mut().backend_dropped = true;
  }
}

impl lio_core::backend::BufRings for BufRingAuditBackend {
  unsafe fn register_buf_ring(
    &mut self,
    group: u16,
    base_ptr: *mut u8,
    _buf_size: u32,
    _count: u16,
  ) -> Result<()> {
    self.state.borrow_mut().registered.push((group, base_ptr));
    Ok(())
  }

  fn unregister_buf_ring(&mut self, group: u16) -> Result<()> {
    let mut s = self.state.borrow_mut();
    if s.fail_unregister {
      return Err(Error::new(ErrorKind::ResourceBusy));
    }
    s.registered.retain(|(g, _)| *g != group);
    Ok(())
  }

  unsafe fn replenish_buf(
    &mut self,
    group: u16,
    buf_id: u16,
    ptr: *mut u8,
    _len: u32,
  ) {
    let mut s = self.state.borrow_mut();
    assert!(
      s.registered.iter().any(|(g, _)| *g == group),
      "replenish_buf called on unregistered group {group}"
    );
    s.replenished.push((group, buf_id, ptr));
  }
}

impl IoBackend for BufRingAuditBackend {
  fn init(&mut self, _cap: usize, _alloc: AllocHandle) -> Result<()> {
    Ok(())
  }

  fn now(&self) -> Instant {
    Instant::ZERO
  }

  fn raw_close(&self) -> RawCloseFn {
    RawCloseFn::noop()
  }

  fn buf_rings(&mut self) -> Option<&mut dyn lio_core::backend::BufRings> {
    Some(self)
  }

  fn submit(
    &mut self,
    batch: &[Submission<'_>],
    done: &mut Completions<'_>,
  ) -> Result<()> {
    for sub in batch {
      done.push(Cqe::ok(sub.id, 0));
    }
    Ok(())
  }

  fn wait(
    &mut self,
    _timeout: Option<Duration>,
    _done: &mut Completions<'_>,
  ) -> Result<()> {
    Ok(())
  }

  fn cancel(&mut self, _id: OpId, _done: &mut Completions<'_>) {}
}

proptest! {
  #![proptest_config(ProptestConfig::with_cases(64))]

  // New Bug #5: batch(...) with handle-creating ops must not panic with
  // RefCell already mutably borrowed.
  #[test]
  fn prop_batch_handle_creating_ops_no_refcell_panic(
    n in 1usize..6,
    use_fixed in any::<bool>(),
  ) {
    let caps = if use_fixed {
      Caps {
        flags: CapFlags::FIXED_FILES,
        fixed_base: 4,
        fixed_files: 16,
        ..Caps::NONE
      }
    } else {
      Caps::NONE
    };
    let backend = ScriptedBackend::new_in(GLOBAL.handle()).with_caps(caps);
    let lio =
      Lio::new_with_allocator(Checked::new(backend.clone()), 16, GLOBAL.handle())
        .unwrap();

    let mut ops_vec = Vec::with_capacity_in(n, GLOBAL.handle());
    for _ in 0..n {
      ops_vec.push(api::openat(
        &DirHandle::cwd(),
        "a.txt",
        OpenFlags::READ,
        FileMode::empty(),
      ));
    }
    let rx_vec = batch(ops_vec).with_lio(&lio).send_local();
    let rx_tuple = batch((
      api::openat(&DirHandle::cwd(), "b.txt", OpenFlags::READ, FileMode::empty()),
      api::nop(),
    ))
    .with_lio(&lio)
    .send_local();

    for _ in 0..8 {
      lio.try_run().unwrap();
      for id in backend.in_flight() {
        backend.complete_ok(id, 7);
      }
      lio.try_run().unwrap();
    }
    let vec_res = rx_vec.try_recv().unwrap();
    prop_assert_eq!(vec_res.len(), n);
    for r in vec_res {
      prop_assert!(r.is_ok());
    }
    let (h_res, nop_res) = rx_tuple.try_recv().unwrap();
    prop_assert!(h_res.is_ok());
    prop_assert!(nop_res.is_ok());
  }

  // New Bug #6: Group driven via IoStream::next() (new SlabKey per item) must
  // rebind remaining children and never deadlock.
  #[test]
  fn prop_group_io_stream_next_rebind_never_loses_wakeups(
    n in 2usize..8,
    reverse in any::<bool>(),
  ) {
    struct PreloadedGroup {
      n: usize,
      started: bool,
      group: Group<api::ops::Nop>,
    }
    impl OpStream for PreloadedGroup {
      type Item = Result<()>;
      fn poll_next<'a>(&mut self, mut cx: Cx<'a>) -> Next<'a, Self::Item> {
        if !self.started {
          self.started = true;
          for _ in 0..self.n {
            let _ = self.group.push(&mut cx, api::nop().into_model());
          }
        }
        self.group.poll_next(cx)
      }
    }

    let backend = ScriptedBackend::new_in(GLOBAL.handle());
    let lio = Lio::new_with_allocator(
      Checked::new(backend.clone()),
      n + 8,
      GLOBAL.handle(),
    )
    .unwrap();
    let mut stream = lio_core::IoStream::on(
      PreloadedGroup { n, started: false, group: Group::new() },
      lio.clone(),
    );
    let mut waker_cx = core::task::Context::from_waker(core::task::Waker::noop());
    let mut got = 0usize;
    for _ in 0..n {
      let mut fut = core::pin::pin!(stream.next());
      let mut resolved = false;
      for _ in 0..8 {
        if let core::task::Poll::Ready(Some(res)) = fut.as_mut().poll(&mut waker_cx) {
          prop_assert!(res.is_ok());
          got += 1;
          resolved = true;
          break;
        }
        let mut inflight = backend.in_flight();
        if reverse {
          inflight.reverse();
        }
        if let Some(&id) = inflight.first() {
          backend.complete_ok(id, 0);
        }
        lio.try_run().unwrap();
      }
      prop_assert!(resolved, "IoStream::next deadlocked at item {got}/{n}");
    }
    prop_assert_eq!(got, n);
  }

  // New Bugs #2 & #3: unregister_buf_group preserves pool on error, purges stale
  // buf_returns, and DriverInner::drop drops backend before freeing buf_groups.
  #[test]
  fn prop_buf_group_unregister_and_drop_ordering(
    group in 1u16..16,
    fail_first in any::<bool>(),
  ) {
    let (alloc, live) = CountingAlloc::new();
    let handle = AllocHandle::new(alloc).unwrap();
    let backend = BufRingAuditBackend::new();
    let audit = Rc::clone(&backend.state);
    {
      let lio =
        Lio::new_with_allocator(backend, 8, handle.clone()).unwrap();
      lio.register_buf_group(group, 64, 4).unwrap();
      if fail_first {
        audit.borrow_mut().fail_unregister = true;
        prop_assert!(lio.unregister_buf_group(group).is_err());
        audit.borrow_mut().fail_unregister = false;
      }
      lio.unregister_buf_group(group).unwrap();
      lio.try_run().unwrap();
      lio.register_buf_group(group, 64, 4).unwrap();
    }
    prop_assert!(audit.borrow().backend_dropped);
    drop(handle);
    prop_assert_eq!(live.get(), 0);
  }
}
