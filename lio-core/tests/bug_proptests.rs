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

  // New Bug 1: Explicitly closing a kernel-allocated fixed handle (from
  // AcceptMulti with fixed_base > 0) must not panic in FixedTable::release_unused.
  #[test]
  fn prop_close_kernel_allocated_fixed_handle_never_panics(
    fixed_base in 1u32..16,
    n_conns in 1usize..5,
  ) {
    let backend = ScriptedBackend::new_in(GLOBAL.handle()).with_caps(Caps {
      flags: CapFlags::ACCEPT_MULTI | CapFlags::FIXED_FILES,
      fixed_base,
      fixed_files: 4,
      ..Caps::NONE
    });
    let lio = Lio::new_with_allocator(
      Checked::new(backend.clone()),
      16,
      GLOBAL.handle(),
    )
    .unwrap();
    // SAFETY: synthetic listener handle.
    let listener = unsafe {
      Handle::from_raw_in(RawHandle(77), RawCloseFn::noop(), GLOBAL.handle())
    };
    let conns: Rc<RefCell<Vec<Handle>>> = Rc::new(RefCell::new(Vec::new()));
    let sink = Rc::clone(&conns);
    let task = api::accept_multi(&listener)
      .with_lio(&lio)
      .for_each(move |res| {
        if let Ok(h) = res {
          sink.borrow_mut().push(h);
        }
      });
    lio.try_run().unwrap();
    for i in 0..n_conns {
      let id = backend.in_flight()[0];
      let ext_slot = fixed_base.saturating_add(100 + i as u32) as usize;
      backend.complete_with_flags(id, Ok(ext_slot), CqeFlags::MORE, 0);
      lio.try_run().unwrap();
    }
    task.cancel();
    for id in backend.in_flight() {
      backend.complete(id, Err(Error::cancelled()));
    }
    lio.try_run().unwrap();

    let taken: Vec<Handle> = conns.borrow_mut().drain(..).collect();
    prop_assert_eq!(taken.len(), n_conns);
    for h in taken {
      let rx = api::close(h).with_lio(&lio).send_local();
      lio.try_run().unwrap();
      for id in backend.in_flight() {
        backend.complete_ok(id, 0);
      }
      lio.try_run().unwrap();
      prop_assert!(rx.try_recv().unwrap().is_ok());
    }
    lio.try_run().unwrap();
    prop_assert!(backend.in_flight().is_empty());
  }

  // New Bug 2: batch() and Leaf::start_linked_timeout() with pending deferred
  // fixed closes must never panic or corrupt batch_leader.
  #[test]
  fn prop_batch_and_linked_timeout_with_pending_fixed_closes_no_panic(
    n_batch in 2usize..5,
    extra_cap in 0usize..4,
    use_linked_timeout in any::<bool>(),
  ) {
    let backend = ScriptedBackend::new_in(GLOBAL.handle()).with_caps(Caps {
      flags: CapFlags::FIXED_FILES | CapFlags::LINKED_SQES,
      fixed_base: 0,
      fixed_files: 16,
      ..Caps::NONE
    });
    let op_cap = n_batch.max(2) + extra_cap;
    let cfg = LioConfig { op_capacity: op_cap, task_capacity: 16, growable_tasks: false };
    let lio = Lio::new_with_config(
      Checked::new(backend.clone()),
      cfg,
      GLOBAL.handle(),
    )
    .unwrap();

    // Create a fixed handle that we drop inside a poll so its CloseFixed stays
    // in deferred queues until the next drain.
    let rx_seed = api::openat(&DirHandle::cwd(), "s.txt", OpenFlags::READ, FileMode::empty())
      .with_lio(&lio)
      .send_local();
    lio.try_run().unwrap();
    for id in backend.in_flight() {
      backend.complete_ok(id, 0);
    }
    lio.try_run().unwrap();
    let seed = rx_seed.try_recv().unwrap().unwrap();

    type OpenBatch =
      lio_core::sync::Batch<Vec<Io<api::ops::OpenAt<&'static str>>, AllocHandle>>;

    struct DropAndSubmit {
      seed: Option<Handle>,
      n_batch: usize,
      use_linked_timeout: bool,
      phase: u8,
      batch_model: Option<OpenBatch>,
      timed_model: Option<lio_core::model::Timed<api::ops::OpenAt<&'static str>>>,
    }
    impl OpModel for DropAndSubmit {
      type Item = ();
      fn poll<'a>(&mut self, cx: Cx<'a>) -> Step<'a, ()> {
        if self.phase == 0 {
          self.phase = 1;
          drop(self.seed.take());
          if self.use_linked_timeout {
            self.timed_model = Some(
              api::openat(&DirHandle::cwd(), "t.txt", OpenFlags::READ, FileMode::empty())
                .timeout(Duration::from_millis(50))
                .into_model(),
            );
          } else {
            let mut v = Vec::with_capacity_in(self.n_batch, GLOBAL.handle());
            for _ in 0..self.n_batch {
              v.push(api::openat(&DirHandle::cwd(), "b.txt", OpenFlags::READ, FileMode::empty()));
            }
            self.batch_model = Some(batch(v).into_model());
          }
        }
        if let Some(m) = self.timed_model.as_mut() {
          match m.poll(cx) {
            Step::Pending(p) => Step::Pending(p),
            Step::Done(_, c) => Step::Done((), c),
          }
        } else if let Some(m) = self.batch_model.as_mut() {
          match m.poll(cx) {
            Step::Pending(p) => Step::Pending(p),
            Step::Done(_, c) => Step::Done((), c),
          }
        } else {
          Step::Done((), cx)
        }
      }
    }

    let rx = Io::new(DropAndSubmit {
      seed: Some(seed),
      n_batch,
      use_linked_timeout,
      phase: 0,
      batch_model: None,
      timed_model: None,
    })
    .with_lio(&lio)
    .send_local();

    for _ in 0..16 {
      lio.try_run().unwrap();
      for id in backend.in_flight() {
        backend.complete_ok(id, 0);
      }
      lio.try_run().unwrap();
      if rx.try_recv().is_some() {
        break;
      }
    }
    for _ in 0..8 {
      for id in backend.in_flight() {
        backend.complete_ok(id, 0);
      }
      lio.try_run().unwrap();
    }
    prop_assert!(backend.in_flight().is_empty());
  }

  // New Bug 3: Chain with non-deferred CreateAutoFixed before .with_handle()
  // at exact fixed_files capacity must fall back cleanly instead of panicking.
  #[test]
  fn prop_chain_auto_fixed_before_deferred_with_handle_never_panics(
    fixed_files in 1u32..4,
  ) {
    let backend = ScriptedBackend::new_in(GLOBAL.handle()).with_caps(Caps {
      flags: CapFlags::FIXED_FILES | CapFlags::LINKED_SQES,
      fixed_base: 0,
      fixed_files,
      chain_ops: lio_core::backend::OpMask::OPEN_AT
        | lio_core::backend::OpMask::CLOSE_FIXED,
      max_chain_len: 8,
      ..Caps::NONE
    });
    let lio = Lio::new_with_allocator(
      Checked::new(backend.clone()),
      16,
      GLOBAL.handle(),
    )
    .unwrap();
    let rx = lio_core::chain::chain()
      .push(api::openat(&DirHandle::cwd(), "a.txt", OpenFlags::READ, FileMode::empty()))
      .with_handle_in(
        GLOBAL.handle(),
        api::openat(&DirHandle::cwd(), "b.txt", OpenFlags::READ, FileMode::empty()),
        |h, b| b.push(api::close(h)),
      )
      .build()
      .with_lio(&lio)
      .send_local();
    for _ in 0..16 {
      lio.try_run().unwrap();
      for id in backend.in_flight() {
        backend.complete_ok(id, 0);
      }
      lio.try_run().unwrap();
      if rx.try_recv().is_some() {
        break;
      }
    }
    for _ in 0..8 {
      for id in backend.in_flight() {
        backend.complete_ok(id, 0);
      }
      lio.try_run().unwrap();
    }
    prop_assert!(backend.in_flight().is_empty());
  }

  // New Bug 5 + Historical Bug E10: Cancelling ops still queued in turn_batch
  // (both unlinked swap-remove and Link::Soft linked timeout) preserves
  // turn_batch_idx bijection and never submits orphan LinkTimeouts.
  #[test]
  fn prop_turn_batch_cancel_and_soft_link_cascade(
    n in 2usize..10,
    cancel_mask in prop::collection::vec(any::<bool>(), 2..10),
    with_linked_timeout in any::<bool>(),
  ) {
    let flags = if with_linked_timeout { CapFlags::LINKED_SQES } else { CapFlags::empty() };
    let backend = ScriptedBackend::new_in(GLOBAL.handle())
      .with_caps(Caps { flags, ..Caps::NONE });
    let lio = Lio::new_with_allocator(
      Checked::new(backend.clone()),
      n * 2 + 8,
      GLOBAL.handle(),
    )
    .unwrap();

    struct CancelInTurnModel {
      n: usize,
      cancel_mask: Vec<bool>,
      with_linked_timeout: bool,
      group: Group<lio_core::model::Timed<api::ops::Nop>>,
      ids: Vec<lio_core::sync::ChildId>,
      step: u8,
    }
    impl OpModel for CancelInTurnModel {
      type Item = usize;
      fn poll<'a>(&mut self, mut cx: Cx<'a>) -> Step<'a, usize> {
        if self.step == 0 {
          self.step = 1;
          for _ in 0..self.n {
            let dur = if self.with_linked_timeout {
              Duration::from_secs(10)
            } else {
              Duration::from_secs(60)
            };
            let id = self.group.push(&mut cx, api::nop().timeout(dur).into_model());
            self.ids.push(id);
          }
          // Poll once so children submit into turn_batch before flush.
          let _ = self.group.poll_next(cx.reborrow());
          for (i, &id) in self.ids.iter().enumerate() {
            if self.cancel_mask.get(i).copied().unwrap_or(false) {
              self.group.cancel(id);
            }
          }
        }
        let mut done = 0;
        loop {
          match self.group.poll_next(cx.reborrow()) {
            Next::Item(_, _) => done += 1,
            Next::End(_) => return Step::Done(done, cx),
            Next::Pending(_) => return Step::Pending(cx.park()),
          }
        }
      }
    }

    let rx = Io::new(CancelInTurnModel {
      n,
      cancel_mask,
      with_linked_timeout,
      group: Group::new(),
      ids: Vec::new(),
      step: 0,
    })
    .with_lio(&lio)
    .send_local();

    for _ in 0..16 {
      lio.try_run().unwrap();
      for id in backend.in_flight() {
        backend.complete_ok(id, 0);
      }
      lio.try_run().unwrap();
      if rx.try_recv().is_some() {
        break;
      }
    }
    prop_assert!(backend.in_flight().is_empty());
  }

  // New Bug 6: Abandoning an in-flight api::close(fixed_handle) that races with
  // kernel Ok(0) marks the handle closed_in_ring and does not emit a duplicate CloseFixed.
  #[test]
  fn prop_close_fixed_raced_abandon_no_duplicate_close(count in 1usize..5) {
    let backend = ScriptedBackend::new_in(GLOBAL.handle()).with_caps(Caps {
      flags: CapFlags::FIXED_FILES,
      fixed_base: 0,
      fixed_files: 8,
      ..Caps::NONE
    });
    let lio = Lio::new_with_allocator(
      Checked::new(backend.clone()),
      16,
      GLOBAL.handle(),
    )
    .unwrap();
    for _ in 0..count {
      let rx = api::openat(&DirHandle::cwd(), "c.txt", OpenFlags::READ, FileMode::empty())
        .with_lio(&lio)
        .send_local();
      lio.try_run().unwrap();
      for id in backend.in_flight() {
        backend.complete_ok(id, 0);
      }
      lio.try_run().unwrap();
      let h = rx.try_recv().unwrap().unwrap();

      let close_rx = api::close(h).with_lio(&lio).send_local();
      lio.try_run().unwrap();
      let close_ids = backend.in_flight();
      prop_assert_eq!(close_ids.len(), 1);
      // Abandon the close op while in flight, then complete it Ok(0) (raced).
      drop(close_rx);
      backend.complete_ok(close_ids[0], 0);
      lio.try_run().unwrap();
      // Must NOT have staged a second CloseFixed!
      prop_assert!(backend.in_flight().is_empty());
    }
  }

  // Historical Bug A1 (473c034): Cancelled RecvMulti racing with non-EOF Ok CQE
  // (with or without MORE) must never rearm; spurious Cancelled before cancel rearms.
  #[test]
  fn prop_recv_multi_cancel_monotonicity_and_spurious_cancel(
    spurious_cancels in 0usize..3,
    raced_with_more in any::<bool>(),
    raced_len in 1usize..32,
  ) {
    let backend = ScriptedBackend::new_in(GLOBAL.handle()).with_caps(Caps {
      flags: CapFlags::RECV_MULTI,
      ..Caps::NONE
    });
    let lio = Lio::new_with_allocator(
      Checked::new(backend.clone()),
      16,
      GLOBAL.handle(),
    )
    .unwrap();
    lio.register_buf_group(1, 64, 8).unwrap();
    // SAFETY: synthetic socket handle.
    let sock = unsafe {
      Handle::from_raw_in(RawHandle(55), RawCloseFn::noop(), GLOBAL.handle())
    };
    let seen = Rc::new(RefCell::new(Vec::<usize>::new()));
    let sink = Rc::clone(&seen);
    let task = api::recv_multi(&sock, 1, None)
      .with_lio(&lio)
      .for_each(move |res| {
        if let Ok(buf) = res {
          sink.borrow_mut().push(buf.len());
        }
      });
    lio.try_run().unwrap();
    for _ in 0..spurious_cancels {
      let id = backend.in_flight()[0];
      backend.complete(id, Err(Error::cancelled()));
      lio.try_run().unwrap();
      prop_assert!(seen.borrow().is_empty());
      prop_assert_eq!(backend.in_flight().len(), 1);
    }
    task.cancel();
    // Deliver a raced non-EOF Ok CQE after cancel.
    if let Some(&id) = backend.in_flight().first() {
      let flags = if raced_with_more { CqeFlags::MORE } else { CqeFlags::empty() };
      backend.complete_with_flags(id, Ok(raced_len), flags, 0);
      lio.try_run().unwrap();
      if raced_with_more {
        for rem in backend.in_flight() {
          backend.complete(rem, Err(Error::cancelled()));
        }
        lio.try_run().unwrap();
      }
    }
    prop_assert!(backend.in_flight().is_empty());
  }

  // Historical Bugs B2 & B3 (8d126b5, 473c034): Explicit cancel vs timer expiry
  // resolution across both Linked and Wheel modes, plus nested Init cancel.
  #[test]
  fn prop_timed_cancel_vs_expiry_resolution(
    use_linked in any::<bool>(),
    explicit_cancel in any::<bool>(),
    timer_fires in any::<bool>(),
    primary_ok in any::<bool>(),
  ) {
    let flags = if use_linked { CapFlags::LINKED_SQES } else { CapFlags::empty() };
    let backend = ScriptedBackend::new_in(GLOBAL.handle())
      .with_caps(Caps { flags, ..Caps::NONE });
    let lio = Lio::new_with_allocator(
      Checked::new(backend.clone()),
      16,
      GLOBAL.handle(),
    )
    .unwrap();
    lio_core::time::pause(&lio);

    let mut fut = api::nop()
      .timeout(Duration::from_millis(10))
      .with_lio(&lio)
      .into_future();
    let mut wcx = core::task::Context::from_waker(core::task::Waker::noop());
    prop_assert!(core::pin::Pin::new(&mut fut).poll(&mut wcx).is_pending());
    lio.try_run().unwrap();

    if explicit_cancel {
      fut.cancel();
    }
    if timer_fires {
      lio_core::time::advance(&lio, Duration::from_millis(20));
      lio.try_run().unwrap();
    }
    let inflight = backend.in_flight();
    if use_linked && inflight.len() == 2 {
      // inflight[0] = primary, inflight[1] = LinkTimeout
      if primary_ok {
        backend.complete_ok(inflight[0], 0);
        backend.complete(inflight[1], Err(Error::cancelled()));
      } else {
        backend.complete(inflight[0], Err(Error::cancelled()));
        if timer_fires {
          backend.complete_ok(inflight[1], 0);
        } else {
          backend.complete(inflight[1], Err(Error::cancelled()));
        }
      }
    } else {
      for id in inflight {
        if primary_ok {
          backend.complete_ok(id, 0);
        } else {
          backend.complete(id, Err(Error::cancelled()));
        }
      }
    }
    lio.try_run().unwrap();
    if !explicit_cancel && !timer_fires && !primary_ok {
      // Complete remaining if needed
      for id in backend.in_flight() {
        backend.complete(id, Err(Error::cancelled()));
      }
      lio.try_run().unwrap();
    }
    let core::task::Poll::Ready(res) = core::pin::Pin::new(&mut fut).poll(&mut wcx) else {
      prop_assert!(false, "timed future did not resolve");
      unreachable!()
    };
    if primary_ok {
      prop_assert!(res.is_ok());
    } else if explicit_cancel {
      prop_assert_eq!(res.unwrap_err().kind(), ErrorKind::Cancelled);
    } else if timer_fires {
      prop_assert_eq!(res.unwrap_err().kind(), ErrorKind::TimedOut);
    } else {
      prop_assert_eq!(res.unwrap_err().kind(), ErrorKind::Cancelled);
    }
  }

  // Historical Bug C4 (6a24beb, c115221, 473c034): TimeManager pause/resume/advance
  // passes None to wait for paused future timers and Some(ZERO) for expired timers.
  #[test]
  fn prop_time_manager_pause_resume_advance_and_wait_timeout(
    delay_ms in 5u64..200,
    advance_ms in 0u64..250,
  ) {
    #[derive(Copy, Clone, Debug, PartialEq, Eq)]
    enum RecordedWait {
      None,
      Wait(Option<Duration>),
    }

    #[derive(Clone)]
    struct TimeoutRecordBackend {
      now: Rc<Cell<Instant>>,
      last_timeout: Rc<Cell<RecordedWait>>,
    }
    impl IoBackend for TimeoutRecordBackend {
      fn init(&mut self, _: usize, _: AllocHandle) -> Result<()> { Ok(()) }
      fn now(&self) -> Instant { self.now.get() }
      fn raw_close(&self) -> RawCloseFn { RawCloseFn::noop() }
      fn submit(&mut self, _: &[Submission<'_>], _: &mut Completions<'_>) -> Result<()> { Ok(()) }
      fn wait(&mut self, timeout: Option<Duration>, _: &mut Completions<'_>) -> Result<()> {
        self.last_timeout.set(RecordedWait::Wait(timeout));
        Ok(())
      }
      fn cancel(&mut self, _: OpId, _: &mut Completions<'_>) {}
    }

    let rec = TimeoutRecordBackend {
      now: Rc::new(Cell::new(Instant::ZERO)),
      last_timeout: Rc::new(Cell::new(RecordedWait::None)),
    };
    let lio = Lio::new_with_allocator(rec.clone(), 8, GLOBAL.handle()).unwrap();
    lio_core::time::pause(&lio);
    let _rx = api::sleep(Duration::from_millis(delay_ms)).with_lio(&lio).send_local();
    lio.try_run().unwrap();

    // While paused with a future timer, wait() must receive None (never wake).
    lio.run().unwrap();
    prop_assert_eq!(rec.last_timeout.get(), RecordedWait::Wait(None));

    // Advance paused time and verify monotonicity + firing.
    let before = lio.now();
    lio_core::time::advance(&lio, Duration::from_millis(advance_ms));
    let after = lio.now();
    prop_assert!(after >= before);
    if advance_ms >= delay_ms {
      lio.run_timeout(Duration::from_secs(1)).unwrap();
      prop_assert_eq!(rec.last_timeout.get(), RecordedWait::Wait(Some(Duration::ZERO)));
    }
    lio_core::time::resume(&lio);
    prop_assert!(lio.now() >= after);
  }

  // Historical Bugs E8 & E9 (5f59cd7, 9f0d927, abc3179, 4c2f277, c5fe4ed):
  // Reentrant when_done callbacks and panicking OpModel::poll never leak slots.
  #[test]
  fn prop_when_done_reentrancy_and_poll_panic_no_slot_leak(
    n in 2usize..7,
    panic_idx in 0usize..6,
  ) {
    let backend = ScriptedBackend::new_in(GLOBAL.handle());
    let cfg = LioConfig { op_capacity: n + 4, task_capacity: 16, growable_tasks: false };
    let lio = Lio::new_with_config(
      Checked::new(backend.clone()),
      cfg,
      GLOBAL.handle(),
    )
    .unwrap();

    // First verify OpModel::poll panicking on first poll does not leak slots.
    struct PanicOnPoll;
    impl OpModel for PanicOnPoll {
      type Item = ();
      fn poll<'a>(&mut self, _cx: Cx<'a>) -> Step<'a, ()> {
        panic!("intentional poll panic");
      }
    }
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
      let _ = Io::new(PanicOnPoll).with_lio(&lio).send_local();
    }));
    prop_assert!(res.is_err());

    // Spawn n ops where one when_done panics and another submits a follow-up.
    let delivered = Rc::new(Cell::new(0usize));
    let follow_done = Rc::new(Cell::new(false));
    let target_panic = panic_idx % n;
    for i in 0..n {
      let d = Rc::clone(&delivered);
      let fd = Rc::clone(&follow_done);
      let lio_c = lio.clone();
      api::nop()
        .with_lio(&lio)
        .when_done(move |_| {
          d.set(d.get() + 1);
          assert!(i != target_panic, "intentional callback panic");
          if i == (target_panic + 1) % n {
            let fd2 = Rc::clone(&fd);
            let _ = api::nop().with_lio(&lio_c).when_done(move |_| fd2.set(true));
          }
        });
      let _ = i;
    }
    lio.try_run().unwrap();
    for id in backend.in_flight() {
      backend.complete_ok(id, 0);
    }
    for _ in 0..8 {
      let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = lio.try_run();
      }));
      for id in backend.in_flight() {
        backend.complete_ok(id, 0);
      }
      if delivered.get() == n && follow_done.get() && backend.in_flight().is_empty() {
        break;
      }
    }
    prop_assert_eq!(delivered.get(), n);
    prop_assert!(follow_done.get());
    prop_assert!(backend.in_flight().is_empty());
  }

  // Historical Bug F11 (8d126b5): Batch (vec & tuple) driven via IoStream::next()
  // rebinds leader parent_task and never loses wakeups.
  #[test]
  fn prop_batch_io_stream_next_rebind_never_loses_wakeups(
    n in 2usize..7,
    reverse in any::<bool>(),
  ) {
    struct BatchStream {
      n: usize,
      started: bool,
      b: Option<lio_core::sync::Batch<Vec<Io<api::ops::Nop>, AllocHandle>>>,
    }
    impl OpStream for BatchStream {
      type Item = usize;
      fn poll_next<'a>(&mut self, cx: Cx<'a>) -> Next<'a, usize> {
        if !self.started {
          self.started = true;
          let mut v = Vec::with_capacity_in(self.n, GLOBAL.handle());
          for _ in 0..self.n {
            v.push(api::nop());
          }
          self.b = Some(batch(v).into_model());
          // Yield a dummy item so the second next() allocates a fresh task key.
          return Next::Item(0, cx);
        }
        let Some(b) = self.b.as_mut() else {
          return Next::End(cx);
        };
        match b.poll(cx) {
          Step::Pending(p) => Next::Pending(p),
          Step::Done(out, c) => {
            self.b = None;
            Next::Item(out.len(), c)
          }
        }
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
      BatchStream { n, started: false, b: None },
      lio.clone(),
    );
    let mut wcx = core::task::Context::from_waker(core::task::Waker::noop());
    // First next() returns 0 immediately.
    {
      let mut f0 = core::pin::pin!(stream.next());
      prop_assert_eq!(f0.as_mut().poll(&mut wcx), core::task::Poll::Ready(Some(0)));
    }

    // Second next() polls the batch under a new task key.
    let mut f1 = core::pin::pin!(stream.next());
    let mut resolved = None;
    for _ in 0..16 {
      if let core::task::Poll::Ready(v) = f1.as_mut().poll(&mut wcx) {
        resolved = v;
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
    prop_assert_eq!(resolved, Some(n));
  }

  // Historical Bug I14 (09b1e84, 8440129, 19070e1): Dropped-driver LocalReceiver
  // returns Some/None cleanly without panicking.
  #[test]
  fn prop_dropped_driver_receiver_behavior(
    n in 1usize..6,
    complete_count in 0usize..6,
  ) {
    let backend = ScriptedBackend::new_in(GLOBAL.handle());
    let lio = Lio::new_with_allocator(
      Checked::new(backend.clone()),
      n + 4,
      GLOBAL.handle(),
    )
    .unwrap();
    let mut rxs = Vec::new();
    for _ in 0..n {
      rxs.push(api::nop().with_lio(&lio).send_local());
    }
    lio.try_run().unwrap();
    let k = complete_count.min(n);
    for id in backend.in_flight().into_iter().take(k) {
      backend.complete_ok(id, 0);
    }
    lio.try_run().unwrap();
    // Cancel remaining so Checked drop is clean.
    for id in backend.in_flight() {
      backend.complete(id, Err(Error::cancelled()));
    }
    drop(lio);
    let mut ready = 0usize;
    for rx in rxs {
      if rx.try_recv().is_some() {
        ready += 1;
      }
    }
    prop_assert!(ready >= k);
  }

  // Historical Bug J15 (8d126b5, 19070e1, 5100a30): Empty vectored buffer
  // collections and SliceMut::uninit_tail work end-to-end without panicking.
  #[test]
  fn prop_empty_vectored_bufs_and_uninit_tail_end_to_end(
    lens in prop::collection::vec(0usize..8, 0..5),
    prefix in 0usize..8,
    extra_cap in 0usize..8,
  ) {
    let backend = ScriptedBackend::new_in(GLOBAL.handle());
    let lio = Lio::new_with_allocator(
      Checked::new(backend.clone()),
      8,
      GLOBAL.handle(),
    )
    .unwrap();
    let fd = Handle::stdin();

    let bufs: Vec<Vec<u8>> = lens.iter().map(|&l| vec![0xAA; l]).collect();
    let rx_w = api::write(&fd, bufs).with_lio(&lio).send_local();
    lio.try_run().unwrap();
    for id in backend.in_flight() {
      backend.complete_ok(id, 0);
    }
    lio.try_run().unwrap();
    let (res, _) = rx_w.try_recv().unwrap();
    prop_assert!(res.is_ok());

    let mut v = Vec::with_capacity(prefix + extra_cap);
    v.resize(prefix, 0x5Au8);
    let slice = SliceMut::uninit_tail(v);
    let rx_r = api::read(&fd, slice).with_lio(&lio).send_local();
    lio.try_run().unwrap();
    for id in backend.in_flight() {
      backend.complete_ok(id, extra_cap);
    }
    lio.try_run().unwrap();
    let (res_r, out) = rx_r.try_recv().unwrap();
    prop_assert!(res_r.is_ok());
    let out_vec = out.into_inner();
    prop_assert_eq!(out_vec.len(), prefix + extra_cap);
    prop_assert!(out_vec[..prefix].iter().all(|&b| b == 0x5A));
  }
}
