use std::alloc::{AllocError, Allocator, Global, Layout};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::future::{Future, IntoFuture};
use std::io;
use std::ptr::NonNull;
use std::rc::Rc;
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use super::*;
use crate::Lio;
use crate::api;
use crate::backend::testing::ScriptedBackend;
use crate::backend::{Done, IoBackend, OpKey, Queued, Started};

// ============================================================================
// Tracking & failing test allocators
// ============================================================================

#[derive(Default)]
struct TrackStats {
  live: HashMap<usize, Layout>,
  total_allocs: usize,
  total_deallocs: usize,
  live_bytes: usize,
  peak_bytes: usize,
  fail_after: Option<usize>,
  dropped: bool,
}

#[derive(Clone)]
struct TrackingAlloc {
  stats: Rc<RefCell<TrackStats>>,
}

impl TrackingAlloc {
  fn new() -> (Self, Rc<RefCell<TrackStats>>) {
    let stats = Rc::new(RefCell::new(TrackStats::default()));
    (Self { stats: Rc::clone(&stats) }, stats)
  }

  fn failing_after(limit: usize) -> (Self, Rc<RefCell<TrackStats>>) {
    let stats = Rc::new(RefCell::new(TrackStats {
      fail_after: Some(limit),
      ..TrackStats::default()
    }));
    (Self { stats: Rc::clone(&stats) }, stats)
  }
}

/// Owned wrapper that records when the allocator value itself is dropped.
struct DropTrackedAlloc {
  inner: TrackingAlloc,
}

impl Drop for DropTrackedAlloc {
  fn drop(&mut self) {
    self.inner.stats.borrow_mut().dropped = true;
  }
}

// SAFETY: delegates to `Global` while recording every live allocation.
unsafe impl Allocator for TrackingAlloc {
  fn allocate(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
    {
      let stats = self.stats.borrow();
      if let Some(limit) = stats.fail_after
        && stats.total_allocs >= limit
      {
        return Err(AllocError);
      }
    }
    let ptr = Global.allocate(layout)?;
    let mut stats = self.stats.borrow_mut();
    stats.total_allocs += 1;
    if layout.size() > 0 {
      let addr = ptr.cast::<u8>().as_ptr() as usize;
      assert!(
        stats.live.insert(addr, layout).is_none(),
        "duplicate live allocation address"
      );
      stats.live_bytes += layout.size();
      stats.peak_bytes = stats.peak_bytes.max(stats.live_bytes);
    }
    Ok(ptr)
  }

  unsafe fn deallocate(&self, ptr: NonNull<u8>, layout: Layout) {
    {
      let mut stats = self.stats.borrow_mut();
      stats.total_deallocs += 1;
      if layout.size() > 0 {
        let addr = ptr.as_ptr() as usize;
        let recorded = stats
          .live
          .remove(&addr)
          .expect("deallocating an address that is not live");
        assert_eq!(recorded, layout, "deallocate layout mismatch");
        stats.live_bytes -= layout.size();
      }
    }
    // SAFETY: `ptr` was allocated by `Global` with `layout`.
    unsafe { Global.deallocate(ptr, layout) };
  }
}

// SAFETY: delegates to `TrackingAlloc`.
unsafe impl Allocator for DropTrackedAlloc {
  fn allocate(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
    self.inner.allocate(layout)
  }

  unsafe fn deallocate(&self, ptr: NonNull<u8>, layout: Layout) {
    // SAFETY: delegated to `TrackingAlloc`.
    unsafe { self.inner.deallocate(ptr, layout) };
  }
}

/// High-alignment custom allocator to verify `ErasedAllocBox<A>` layout.
#[repr(align(64))]
struct AlignedAlloc {
  inner: TrackingAlloc,
  _pad: [u8; 64],
}

// SAFETY: delegates to `TrackingAlloc`.
unsafe impl Allocator for AlignedAlloc {
  fn allocate(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
    self.inner.allocate(layout)
  }

  unsafe fn deallocate(&self, ptr: NonNull<u8>, layout: Layout) {
    // SAFETY: delegated to `TrackingAlloc`.
    unsafe { self.inner.deallocate(ptr, layout) };
  }
}

// ============================================================================
// AllocHandle tests
// ============================================================================

#[test]
fn alloc_handle_global_fast_path_and_custom_lifecycle() {
  assert_eq!(size_of::<AllocHandle>(), size_of::<*const ()>());

  let h_global = AllocHandle::new(Global).unwrap();
  assert!(h_global.0.is_none());
  assert_eq!(format!("{h_global:?}"), "AllocHandle(Global)");

  // Exercise `std::alloc::Allocator` methods on the `Global` fast path.
  let l16 = Layout::from_size_align(16, 8).unwrap();
  let l64 = Layout::from_size_align(64, 8).unwrap();
  let p = h_global.allocate(l16).unwrap();
  // SAFETY: `p` is 16 writable bytes.
  unsafe { p.cast::<u8>().as_ptr().write_bytes(0x5A, 16) };
  // SAFETY: `p` was allocated by `h_global` with `l16`.
  let p = unsafe { h_global.grow(p.cast(), l16, l64).unwrap() };
  // SAFETY: first 16 bytes preserved by `grow`.
  let prefix =
    unsafe { std::slice::from_raw_parts(p.cast::<u8>().as_ptr(), 16) };
  assert_eq!(prefix, [0x5A; 16]);
  // SAFETY: `p` was allocated by `h_global` with `l64`.
  unsafe { h_global.deallocate(p.cast(), l64) };

  let (tracking, stats) = TrackingAlloc::new();
  let handle = AllocHandle::new(DropTrackedAlloc { inner: tracking }).unwrap();
  assert!(handle.0.is_some());
  assert_eq!(format!("{handle:?}"), "AllocHandle(Custom)");
  assert_eq!(stats.borrow().live.len(), 1);
  assert!(!stats.borrow().dropped);

  // Exercise `std::alloc::Allocator` (`allocate`, `grow`, `deallocate`) on the
  // custom allocator path.
  let p = handle.allocate(l16).unwrap();
  // SAFETY: `p` is 16 writable bytes.
  unsafe { p.cast::<u8>().as_ptr().write_bytes(0x3C, 16) };
  // SAFETY: `p` was allocated by `handle` with `l16`.
  let p = unsafe { handle.grow(p.cast(), l16, l64).unwrap() };
  // SAFETY: first 16 bytes preserved by `grow`.
  let prefix =
    unsafe { std::slice::from_raw_parts(p.cast::<u8>().as_ptr(), 16) };
  assert_eq!(prefix, [0x3C; 16]);
  // SAFETY: `p` was allocated by `handle` with `l64`.
  unsafe { handle.deallocate(p.cast(), l64) };

  let cloned = handle.clone();
  drop(handle);
  assert!(!stats.borrow().dropped);
  assert_eq!(stats.borrow().live.len(), 1);

  drop(cloned);
  assert!(stats.borrow().dropped);
  assert_eq!(stats.borrow().live_bytes, 0);
  assert!(stats.borrow().live.is_empty());

  // High-alignment custom allocator inside `AllocHandle`.
  let (tracking, stats) = TrackingAlloc::new();
  let handle =
    AllocHandle::new(AlignedAlloc { inner: tracking, _pad: [0; 64] }).unwrap();
  let l = Layout::from_size_align(32, 8).unwrap();
  let block = handle.allocate(l).unwrap();
  // SAFETY: `block` was allocated via `handle` with `l`.
  unsafe { handle.deallocate(block.cast(), l) };
  drop(handle);
  assert_eq!(stats.borrow().live_bytes, 0);

  // Failing allocator on `AllocHandle::new`.
  let (failing, _) = TrackingAlloc::failing_after(0);
  assert_eq!(AllocHandle::new(failing).unwrap_err(), AllocError);
}

// ============================================================================
// Arena tests
// ============================================================================

#[test]
fn arena_zst_alignment_provenance_growth_reset_and_oom() {
  #[repr(align(64))]
  struct Aligned64([u8; 64]);

  let (tracking, stats) = TrackingAlloc::new();
  let mut arena = Arena::new_in(tracking).unwrap();
  assert_eq!(arena.allocated_bytes(), 0);
  assert!(format!("{arena:?}").contains("allocated_bytes: 0"));

  // ZSTs do not allocate a chunk.
  let _ = arena.alloc(());
  let _ = arena.alloc([0u8; 0]);
  let zst_ptr = arena.alloc_layout(Layout::from_size_align(0, 64).unwrap());
  assert_eq!((zst_ptr.as_ptr() as usize) % 64, 0);
  assert_eq!(arena.allocated_bytes(), 0);

  // Sequential allocations with raw pointers kept alive across subsequent
  // `&mut Arena` calls (critical Miri provenance test).
  let p1: *mut u64 = arena.alloc(0x1122_3344_5566_7788u64);
  let p2: *mut u8 = arena.alloc(42u8);
  let p3: *mut Aligned64 = arena.alloc_with(|| Aligned64([0x5A; 64]));
  assert_eq!((p3 as usize) % 64, 0);
  let p4: *mut u32 = arena.alloc(0xDEAD_BEEFu32);

  // Mutate and read all earlier pointers after later allocations completed.
  // SAFETY: all pointers live in the arena and have not been reset.
  unsafe {
    assert_eq!(*p1, 0x1122_3344_5566_7788);
    assert_eq!(*p2, 42);
    assert_eq!((*p3).0, [0x5A; 64]);
    assert_eq!(*p4, 0xDEAD_BEEF);
    *p1 += 1;
    *p2 += 1;
    (*p3).0[63] = 0xAA;
    *p4 ^= 1;
    assert_eq!(*p1, 0x1122_3344_5566_7789);
    assert_eq!(*p2, 43);
    assert_eq!((*p3).0[63], 0xAA);
    assert_eq!(*p4, 0xDEAD_BEEE);
  }

  let first_bytes = arena.allocated_bytes();
  assert!(first_bytes >= 512);

  // Overflow into multiple chunks (including a large over-aligned allocation).
  let big_layout = Layout::from_size_align(1024, 128).unwrap();
  let big_ptr = arena.try_alloc_layout(big_layout).unwrap();
  assert_eq!((big_ptr.as_ptr() as usize) % 128, 0);
  let after_second = arena.allocated_bytes();
  assert!(after_second > first_bytes);

  let huge_ptr = arena
    .try_alloc_layout(Layout::from_size_align(4096, 256).unwrap())
    .unwrap();
  assert_eq!((huge_ptr.as_ptr() as usize) % 256, 0);
  let after_third = arena.allocated_bytes();
  assert!(after_third > after_second);

  // `reset()` frees overflow chunks and keeps the largest active chunk.
  let live_before_reset = stats.borrow().live.len();
  arena.reset();
  let live_after_reset = stats.borrow().live.len();
  assert!(live_after_reset < live_before_reset);
  assert!(arena.allocated_bytes() < after_third);
  assert!(arena.allocated_bytes() >= 4096);

  // Subsequent allocations reuse the active chunk from the exact same address.
  let a = arena.alloc(1u64) as *mut u64 as usize;
  arena.reset();
  let b = arena.alloc(2u64) as *mut u64 as usize;
  assert_eq!(a, b);

  drop(arena);
  assert_eq!(stats.borrow().live_bytes, 0);
  assert!(stats.borrow().live.is_empty());

  // OOM on `try_alloc_layout`.
  let (failing, fstats) = TrackingAlloc::failing_after(1); // allows AllocHandle only
  let mut oom_arena = Arena::new_in(failing).unwrap();
  assert_eq!(oom_arena.try_alloc_layout(Layout::new::<u64>()), Err(AllocError));
  assert_eq!(oom_arena.allocated_bytes(), 0);
  drop(oom_arena);
  assert_eq!(fstats.borrow().live_bytes, 0);
}

// ============================================================================
// try_box_in, try_vec_*, AllocRc/AllocWeak, AllocDeque unit tests
// ============================================================================

#[test]
fn try_box_in_sized_unsized_zst_and_oom() {
  trait Speak {
    fn value(&self) -> usize;
  }
  struct Loud {
    val: usize,
    drops: Rc<Cell<usize>>,
  }
  impl Speak for Loud {
    fn value(&self) -> usize {
      self.val
    }
  }
  impl Drop for Loud {
    fn drop(&mut self) {
      self.drops.set(self.drops.get() + 1);
    }
  }

  let (tracking, stats) = TrackingAlloc::new();
  let handle = AllocHandle::new(tracking).unwrap();
  let drops = Rc::new(Cell::new(0));

  // ZST `try_box_in` does not allocate or deallocate.
  let allocs_before = stats.borrow().total_allocs;
  let deallocs_before = stats.borrow().total_deallocs;
  let zst_box = try_box_in((), handle.clone()).unwrap();
  assert_eq!(stats.borrow().total_allocs, allocs_before);
  drop(zst_box);
  assert_eq!(stats.borrow().total_deallocs, deallocs_before);

  let mut b =
    try_box_in(Loud { val: 7, drops: Rc::clone(&drops) }, handle.clone())
      .unwrap();
  assert_eq!(b.val, 7);
  b.val = 9;
  let dyn_box: Box<dyn Speak, AllocHandle> = b;
  assert_eq!(dyn_box.value(), 9);
  assert_eq!(drops.get(), 0);
  drop(dyn_box);
  assert_eq!(drops.get(), 1);

  drop(handle);
  assert_eq!(stats.borrow().live_bytes, 0);

  // OOM frees nothing and drops the unboxed value cleanly.
  let (failing, fstats) = TrackingAlloc::failing_after(1);
  let handle = AllocHandle::new(failing).unwrap();
  let oom_drops = Rc::new(Cell::new(0));
  let res =
    try_box_in(Loud { val: 1, drops: Rc::clone(&oom_drops) }, handle.clone());
  assert!(res.is_err());
  assert_eq!(oom_drops.get(), 1);
  drop(handle);
  assert_eq!(fstats.borrow().live_bytes, 0);
}

#[test]
#[cfg_attr(not(panic = "unwind"), ignore = "catches a panic")]
fn std_box_in_deallocates_on_drop_panic() {
  struct Bomb;
  impl Drop for Bomb {
    fn drop(&mut self) {
      panic!("boom");
    }
  }

  let (tracking, stats) = TrackingAlloc::new();
  let handle = AllocHandle::new(tracking).unwrap();
  let b = Box::new_in(Bomb, handle.clone());
  let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(b)));
  assert!(res.is_err());
  drop(handle);
  assert_eq!(stats.borrow().live_bytes, 0);
}

#[test]
fn alloc_rc_and_weak_lifecycle() {
  struct ReentrantDrop {
    weak: RefCell<Option<AllocWeak<Self>>>,
    dropped: Rc<Cell<bool>>,
  }
  impl Drop for ReentrantDrop {
    fn drop(&mut self) {
      self.dropped.set(true);
      // Upgrading our own weak during `Drop` must see strong == 0 -> None.
      if let Some(w) = self.weak.borrow().as_ref() {
        assert!(w.upgrade().is_none());
      }
      // Dropping the weak during `Drop` must not free `RcBox` prematurely.
      self.weak.borrow_mut().take();
    }
  }

  let (tracking, stats) = TrackingAlloc::new();
  let handle = AllocHandle::new(tracking).unwrap();

  let empty_weak: AllocWeak<u32> = AllocWeak::new();
  assert!(empty_weak.as_ptr().is_null());
  assert!(empty_weak.upgrade().is_none());
  let empty_clone = empty_weak.clone();
  drop(empty_weak);
  drop(empty_clone);

  let dropped = Rc::new(Cell::new(false));
  let rc = AllocRc::try_new_in(
    ReentrantDrop { weak: RefCell::new(None), dropped: Rc::clone(&dropped) },
    handle.clone(),
  )
  .unwrap();
  assert_eq!(AllocRc::strong_count(&rc), 1);

  let weak_outside = AllocRc::downgrade(&rc);
  assert_eq!(weak_outside.as_ptr(), AllocRc::as_ptr(&rc));
  *rc.weak.borrow_mut() = Some(AllocRc::downgrade(&rc));

  let upgraded = weak_outside.upgrade().unwrap();
  assert_eq!(AllocRc::strong_count(&rc), 2);
  drop(upgraded);
  assert_eq!(AllocRc::strong_count(&rc), 1);

  // Drop last strong while `weak_outside` still lives.
  drop(rc);
  assert!(dropped.get());
  assert!(weak_outside.upgrade().is_none());
  assert!(stats.borrow().live_bytes > 0);

  // Dropping last weak frees the `RcBox`.
  drop(weak_outside);
  drop(handle);
  assert_eq!(stats.borrow().live_bytes, 0);
}

#[test]
fn std_vec_with_alloc_handle_and_zst() {
  let (tracking, stats) = TrackingAlloc::new();
  let handle = AllocHandle::new(tracking).unwrap();

  let mut v: Vec<String, AllocHandle> = Vec::new_in(handle.clone());
  assert!(v.is_empty());
  for i in 0..20 {
    v.push(format!("item-{i}"));
  }
  assert_eq!(v.len(), 20);
  assert_eq!(v.pop().as_deref(), Some("item-19"));
  assert_eq!(v[0], "item-0");

  // ZST vector never allocates.
  let before = stats.borrow().total_allocs;
  let mut zv: Vec<(), AllocHandle> =
    try_vec_with_capacity_in(16, handle.clone()).unwrap();
  assert_eq!(stats.borrow().total_allocs, before);
  zv.push(());
  zv.push(());
  assert_eq!(zv.len(), 2);
  assert_eq!(zv.pop(), Some(()));
  zv.clear();
  drop(zv);

  drop(v);
  drop(handle);
  assert_eq!(stats.borrow().live_bytes, 0);
}

#[test]
fn alloc_deque_wrap_grow_extend_remove_retain() {
  let (tracking, stats) = TrackingAlloc::new();
  let handle = AllocHandle::new(tracking).unwrap();

  let mut d = AllocDeque::try_with_capacity_in(4, handle.clone()).unwrap();
  // Advance head so the ring wraps around.
  for i in 0..3 {
    d.push_back(i);
  }
  assert_eq!(d.pop_front(), Some(0));
  assert_eq!(d.pop_front(), Some(1));
  // Now head == 2, len == 1, cap == 4. Push 3 more to wrap around to physical 0, 1.
  for i in 3..6 {
    d.push_back(i);
  }
  // Growing while wrapped preserves logical FIFO order.
  for i in 6..12 {
    d.push_back(i);
  }
  let items: Vec<i32> = d.iter().copied().collect();
  assert_eq!(items, (2..12).collect::<Vec<_>>());

  // Remove front, middle, back, and out-of-bounds.
  assert_eq!(d.remove(0), Some(2));
  assert_eq!(d.remove(4), Some(7));
  assert_eq!(d.remove(d.len() - 1), Some(11));
  assert_eq!(d.remove(99), None);
  let items: Vec<i32> = d.iter().copied().collect();
  assert_eq!(items, vec![3, 4, 5, 6, 8, 9, 10]);

  // Retain even numbers only (preserving order).
  d.retain(|&x| x % 2 == 0);
  let items: Vec<i32> = d.iter().copied().collect();
  assert_eq!(items, vec![4, 6, 8, 10]);

  // `extend_from_vec` wrapping around the ring buffer.
  let mut src = Vec::new_in(handle.clone());
  for i in 100..110 {
    src.push(i);
  }
  d.extend_from_vec(&mut src);
  assert!(src.is_empty());
  let mut drained = Vec::new();
  while let Some(x) = d.pop_front() {
    drained.push(x);
  }
  assert_eq!(
    drained,
    vec![4, 6, 8, 10, 100, 101, 102, 103, 104, 105, 106, 107, 108, 109]
  );

  // Drop non-empty wrapped deque of Drop types.
  let drops = Rc::new(Cell::new(0));
  struct CountDrop(Rc<Cell<usize>>);
  impl Drop for CountDrop {
    fn drop(&mut self) {
      self.0.set(self.0.get() + 1);
    }
  }
  let mut dd = AllocDeque::try_with_capacity_in(4, handle.clone()).unwrap();
  for _ in 0..3 {
    dd.push_back(CountDrop(Rc::clone(&drops)));
  }
  drop(dd.pop_front());
  drop(dd.pop_front());
  for _ in 0..3 {
    dd.push_back(CountDrop(Rc::clone(&drops)));
  }
  assert_eq!(drops.get(), 2);
  drop(dd);
  assert_eq!(drops.get(), 6);

  drop(d);
  drop(src);
  drop(handle);
  assert_eq!(stats.borrow().live_bytes, 0);
}

// ============================================================================
// End-to-end Lio::new_with_allocator tests
// ============================================================================

#[test]
fn lio_with_custom_allocator_routes_all_bookkeeping_and_frees_on_drop() {
  let (tracking, stats) = TrackingAlloc::new();
  let alloc = DropTrackedAlloc { inner: tracking };
  let lio =
    Lio::new_with_allocator(ScriptedBackend::auto(0), 16, alloc).unwrap();
  assert!(stats.borrow().total_allocs > 0);
  assert!(stats.borrow().live_bytes > 0);
  assert!(!stats.borrow().dropped);

  // 1. Callbacks + futures across multiple rounds.
  let count = Rc::new(Cell::new(0usize));
  for _ in 0..32 {
    let c = Rc::clone(&count);
    api::nop().with_lio(&lio).when_done(move |res| {
      res.unwrap();
      c.set(c.get() + 1);
    });
  }
  while lio.try_run().unwrap() > 0 {}
  assert_eq!(count.get(), 32);

  let mut fut = Box::pin(api::nop().with_lio(&lio).into_future());
  let mut cx = Context::from_waker(Waker::noop());
  assert!(matches!(fut.as_mut().poll(&mut cx), Poll::Pending));
  lio.try_run().unwrap();
  assert!(matches!(fut.as_mut().poll(&mut cx), Poll::Ready(Ok(()))));

  // 2. Timers: schedule, cancel one, fire one.
  crate::time::pause(&lio);
  let fired = Rc::new(Cell::new(false));
  let f = Rc::clone(&fired);
  api::sleep(Duration::from_millis(10)).with_lio(&lio).when_done(move |res| {
    res.unwrap();
    f.set(true);
  });
  let cancelled = api::sleep(Duration::from_millis(20))
    .with_lio(&lio)
    .when_done(|_| panic!("cancelled timer must not fire"));
  cancelled.cancel();
  lio.advance_time_by_ticks(25);
  lio.try_run().unwrap();
  assert!(fired.get());

  // 3. Drop the driver and verify every single byte is freed!
  drop(lio);
  assert!(stats.borrow().dropped, "custom allocator must drop with Lio");
  assert_eq!(stats.borrow().live_bytes, 0);
  assert!(stats.borrow().live.is_empty());
}

#[test]
fn lio_custom_allocator_handles_overflow_cancellation_and_futures() {
  let (tracking, stats) = TrackingAlloc::new();
  let alloc = DropTrackedAlloc { inner: tracking };
  let backend = ScriptedBackend::new();
  let lio = Lio::new_with_allocator(backend.clone(), 4, alloc).unwrap();

  // Fill all 4 slots + queue 6 overflow submissions.
  let done = Rc::new(Cell::new(0usize));
  let mut handles = Vec::new();
  for _ in 0..10 {
    let d = Rc::clone(&done);
    handles.push(api::nop().with_lio(&lio).when_done(move |res| {
      res.unwrap();
      d.set(d.get() + 1);
    }));
  }
  assert!(lio.is_full());

  // Cancel one in-flight op and two queued overflow ops.
  handles.remove(0).cancel();
  handles.remove(5).cancel();
  handles.remove(6).cancel();

  // Also register a future waiting for capacity.
  let mut waiting_fut = Box::pin(api::nop().with_lio(&lio).into_future());
  let mut cx = Context::from_waker(Waker::noop());
  assert!(waiting_fut.as_mut().poll(&mut cx).is_pending());

  // Drain all completions until idle.
  for _ in 0..10 {
    backend.complete_all(0);
    lio.try_run().unwrap();
  }
  assert_eq!(done.get(), 7);
  assert!(matches!(waiting_fut.as_mut().poll(&mut cx), Poll::Pending));
  backend.complete_all(0);
  lio.try_run().unwrap();
  assert!(matches!(waiting_fut.as_mut().poll(&mut cx), Poll::Ready(Ok(()))));

  drop(waiting_fut);
  drop(handles);
  drop(lio);
  assert!(stats.borrow().dropped);
  assert_eq!(stats.borrow().live_bytes, 0);
  assert!(stats.borrow().live.is_empty());
}

#[test]
fn lio_new_with_allocator_zero_cap_does_not_allocate() {
  let (tracking, stats) = TrackingAlloc::new();
  let err = Lio::new_with_allocator(ScriptedBackend::new(), 0, tracking)
    .err()
    .expect("cap 0 must fail");
  assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
  assert_eq!(stats.borrow().total_allocs, 0);
  assert_eq!(stats.borrow().live_bytes, 0);
}

#[test]
fn lio_new_with_allocator_oom_at_every_init_step_leaks_nothing() {
  for fail_at in 0..20 {
    let (failing, stats) = TrackingAlloc::failing_after(fail_at);
    match Lio::new_with_allocator(ScriptedBackend::new(), 4, failing) {
      Ok(lio) => {
        drop(lio);
        assert_eq!(stats.borrow().live_bytes, 0);
        assert!(stats.borrow().live.is_empty());
        break;
      }
      Err(err) => {
        assert_eq!(
          err.kind(),
          io::ErrorKind::OutOfMemory,
          "fail_at={fail_at} returned {err:?}"
        );
        assert_eq!(
          stats.borrow().live_bytes,
          0,
          "memory leaked when init failed at allocation {fail_at}"
        );
        assert!(stats.borrow().live.is_empty());
      }
    }
  }
}

/// Backend that begins every operation and never reports or cancels it.
#[derive(Default)]
struct NeverReports;

impl IoBackend for NeverReports {
  fn init(&mut self, _: usize) -> io::Result<()> {
    Ok(())
  }
  fn resource_close(&self) -> crate::api::resource::ResourceClose {
    crate::api::resource::ResourceClose::noop()
  }

  fn start(
    &mut self,
    op: Queued<'_>,
    _: &mut Arena,
    _: &mut Done<'_>,
  ) -> Started {
    op.begin().0
  }
  fn cancel(&mut self, _: OpKey, _: &mut Done<'_>) {}
  fn wait(&mut self, _: Option<Duration>, _: &mut Done<'_>) -> io::Result<()> {
    Ok(())
  }
}

#[test]
#[cfg_attr(miri, ignore = "leaks the store on purpose")]
fn leaked_shutdown_keeps_custom_allocator_alive_without_uaf() {
  let (tracking, stats) = TrackingAlloc::new();
  let alloc = DropTrackedAlloc { inner: tracking };
  let lio = Lio::new_with_allocator(NeverReports, 1, alloc).unwrap();
  api::nop().with_lio(&lio).when_done(|_| {});
  drop(lio);
  assert!(
    !stats.borrow().dropped,
    "custom allocator must stay alive while leaked registrations keep its memory"
  );
  assert!(stats.borrow().live_bytes > 0);
}

#[test]
fn alloc_rc_debug_and_vec_helpers_edge_cases() {
  struct DropItem {
    id: usize,
    drops: Rc<Cell<usize>>,
  }
  impl Drop for DropItem {
    fn drop(&mut self) {
      self.drops.set(self.drops.get() + 1);
    }
  }

  let (t1, s1) = TrackingAlloc::new();
  let h1 = AllocHandle::new(t1).unwrap();

  let rc = AllocRc::try_new_in(42usize, h1.clone()).unwrap();
  assert_eq!(format!("{rc:?}"), "42");
  drop(rc);

  // `try_with_capacity_in` must not allocate for `cap == 0` OR ZST, and
  // dropping empty/ZST collections must not call `deallocate`.
  let before_allocs = s1.borrow().total_allocs;
  let before_deallocs = s1.borrow().total_deallocs;
  let v_zero = try_vec_with_capacity_in::<u32>(0, h1.clone()).unwrap();
  let v_zst = try_vec_with_capacity_in::<()>(8, h1.clone()).unwrap();
  let d_zero = AllocDeque::<u32>::try_with_capacity_in(0, h1.clone()).unwrap();
  let d_zst = AllocDeque::<()>::try_with_capacity_in(8, h1.clone()).unwrap();
  assert_eq!(s1.borrow().total_allocs, before_allocs);
  drop((v_zero, v_zst, d_zero, d_zst));
  assert_eq!(s1.borrow().total_deallocs, before_deallocs);

  // `try_vec_resize_with` grow from 0 -> 2 -> 5, no-op 5 -> 5, shrink 5 -> 2 -> 0.
  let drops = Rc::new(Cell::new(0usize));
  let mut next_id = 0usize;
  let mut v = Vec::new_in(h1.clone());
  try_vec_resize_with(&mut v, 2, || {
    let id = next_id;
    next_id += 1;
    Ok(DropItem { id, drops: Rc::clone(&drops) })
  })
  .unwrap();
  assert_eq!(v.len(), 2);
  try_vec_resize_with(&mut v, 5, || {
    let id = next_id;
    next_id += 1;
    Ok(DropItem { id, drops: Rc::clone(&drops) })
  })
  .unwrap();
  assert_eq!(v.len(), 5);
  assert_eq!(v.iter().map(|x| x.id).collect::<Vec<_>>(), [0, 1, 2, 3, 4]);
  try_vec_resize_with(&mut v, 5, || {
    unreachable!("no-op resize must not invoke f")
  })
  .unwrap();
  assert_eq!(drops.get(), 0);
  try_vec_resize_with(&mut v, 2, || unreachable!()).unwrap();
  assert_eq!(v.len(), 2);
  assert_eq!(drops.get(), 3);
  drop(v);
  assert_eq!(drops.get(), 5);

  drop(h1);
  assert_eq!(s1.borrow().live_bytes, 0);
  assert!(s1.borrow().live.is_empty());
}

#[test]
fn alloc_deque_wrapped_extend_grow_and_zst() {
  thread_local! {
    static ZST_DROPS: Cell<usize> = const { Cell::new(0) };
  }
  struct TrueZstDrop;
  impl Drop for TrueZstDrop {
    fn drop(&mut self) {
      ZST_DROPS.with(|c| c.set(c.get() + 1));
    }
  }

  let (t1, s1) = TrackingAlloc::new();
  let h1 = AllocHandle::new(t1).unwrap();

  // `AllocDeque::extend_from_vec`: empty no-op and wrapped copy (`second > 0`).
  let mut dq_wrap = AllocDeque::try_with_capacity_in(4, h1.clone()).unwrap();
  let mut empty_src = Vec::new_in(h1.clone());
  dq_wrap.extend_from_vec(&mut empty_src);
  assert!(dq_wrap.is_empty());
  dq_wrap.push_back(1usize);
  dq_wrap.push_back(2);
  dq_wrap.push_back(3);
  assert_eq!(dq_wrap.pop_front(), Some(1));
  assert_eq!(dq_wrap.pop_front(), Some(2));
  let mut more = Vec::new_in(h1.clone());
  more.push(4usize);
  more.push(5);
  more.push(6);
  dq_wrap.extend_from_vec(&mut more);
  assert_eq!(dq_wrap.iter().copied().collect::<Vec<_>>(), [3, 4, 5, 6]);
  assert_eq!(dq_wrap.remove(4), None);
  assert_eq!(dq_wrap.remove(2), Some(5));
  assert_eq!(dq_wrap.iter().copied().collect::<Vec<_>>(), [3, 4, 6]);
  drop((empty_src, more, dq_wrap));

  // Asymmetric wrapped `try_reserve`: `cap = 8, head = 5` so `cap - head != cap / head`.
  let mut dq_grow = AllocDeque::try_with_capacity_in(8, h1.clone()).unwrap();
  for x in 0usize..5 {
    dq_grow.push_back(x);
  }
  for x in 0usize..5 {
    assert_eq!(dq_grow.pop_front(), Some(x));
  }
  for x in 10usize..19 {
    dq_grow.push_back(x);
  }
  assert_eq!(
    dq_grow.iter().copied().collect::<Vec<_>>(),
    [10, 11, 12, 13, 14, 15, 16, 17, 18]
  );
  drop(dq_grow);

  // ZST `AllocDeque::clear`, `Drop`, `remove`, and `extend_from_vec`.
  ZST_DROPS.with(|c| c.set(0));
  let mut zst_dq = AllocDeque::new_in(h1.clone());
  let mut zst_src = Vec::new_in(h1.clone());
  zst_src.push(TrueZstDrop);
  zst_src.push(TrueZstDrop);
  zst_dq.extend_from_vec(&mut zst_src);
  assert_eq!(zst_dq.len(), 2);
  drop(zst_dq.remove(0));
  assert_eq!(ZST_DROPS.with(Cell::get), 1);
  zst_dq.clear();
  assert_eq!(ZST_DROPS.with(Cell::get), 2);
  zst_dq.push_back(TrueZstDrop);
  drop((zst_dq, zst_src));
  assert_eq!(ZST_DROPS.with(Cell::get), 3);

  drop(h1);
  assert_eq!(s1.borrow().live_bytes, 0);
  assert!(s1.borrow().live.is_empty());
}

#[test]
fn alloc_deque_wrapped_clear_and_drop_order() {
  struct OrderedDrop {
    id: usize,
    log: Rc<RefCell<Vec<usize>>>,
  }
  impl Drop for OrderedDrop {
    fn drop(&mut self) {
      self.log.borrow_mut().push(self.id);
    }
  }

  let (t1, s1) = TrackingAlloc::new();
  let h1 = AllocHandle::new(t1).unwrap();
  let drop_order = Rc::new(RefCell::new(Vec::<usize>::new()));

  let mut dq_drop = AllocDeque::try_with_capacity_in(8, h1.clone()).unwrap();
  for id in 0..5 {
    dq_drop.push_back(OrderedDrop { id, log: Rc::clone(&drop_order) });
  }
  for _ in 0..5 {
    drop(dq_drop.pop_front());
  }
  drop_order.borrow_mut().clear();
  // head = 5, cap = 8, len = 5 -> slots 5, 6, 7, 0, 1 are live; 2, 3, 4 are uninit.
  for id in 10..15 {
    dq_drop.push_back(OrderedDrop { id, log: Rc::clone(&drop_order) });
  }
  dq_drop.clear();
  assert!(dq_drop.is_empty());
  assert_eq!(*drop_order.borrow(), [10, 11, 12, 13, 14]);
  dq_drop.clear();
  assert_eq!(*drop_order.borrow(), [10, 11, 12, 13, 14]);

  // Wrap again (head = 5, cap = 8, len = 5) and test `Drop`.
  drop_order.borrow_mut().clear();
  for id in 0..5 {
    dq_drop.push_back(OrderedDrop { id, log: Rc::clone(&drop_order) });
  }
  for _ in 0..5 {
    drop(dq_drop.pop_front());
  }
  drop_order.borrow_mut().clear();
  for id in 20..25 {
    dq_drop.push_back(OrderedDrop { id, log: Rc::clone(&drop_order) });
  }
  drop(dq_drop);
  assert_eq!(*drop_order.borrow(), [20, 21, 22, 23, 24]);

  drop(h1);
  assert_eq!(s1.borrow().live_bytes, 0);
  assert!(s1.borrow().live.is_empty());
}

#[test]
fn alloc_rc_and_weak_alloc_handle_preserve_backing_allocator() {
  let (alloc, stats) = TrackingAlloc::new();
  let handle = AllocHandle::new(alloc).unwrap();
  let rc = AllocRc::new_in(42usize, handle.clone());
  let weak = AllocRc::downgrade(&rc);
  let empty_weak: AllocWeak<usize> = AllocWeak::new();

  let rc_alloc = AllocRc::alloc_handle(&rc);
  let before = stats.borrow().total_allocs;
  let b1 = try_box_in(1u64, rc_alloc).unwrap();
  assert_eq!(stats.borrow().total_allocs, before + 1);
  drop(b1);

  let weak_alloc = weak.alloc_handle();
  let before = stats.borrow().total_allocs;
  let b2 = try_box_in(2u64, weak_alloc).unwrap();
  assert_eq!(stats.borrow().total_allocs, before + 1);
  drop(b2);

  drop(rc);
  let expired_alloc = weak.alloc_handle();
  let before = stats.borrow().total_allocs;
  let b3 = try_box_in(3u64, expired_alloc).unwrap();
  assert_eq!(stats.borrow().total_allocs, before + 1);
  drop(b3);

  let before = stats.borrow().total_allocs;
  let b4 = try_box_in(4u64, empty_weak.alloc_handle()).unwrap();
  assert_eq!(stats.borrow().total_allocs, before);
  drop(b4);

  drop((weak, handle));
  assert_eq!(stats.borrow().live_bytes, 0);
  assert!(stats.borrow().live.is_empty());
}

#[test]
fn lio_chains_and_direct_resources_use_custom_allocator() {
  type ChainOut =
    (crate::BufResult<usize, Vec<u8>>, crate::BufResult<usize, Vec<u8>>);

  #[derive(Default)]
  struct TwoReadChain(Option<crate::model::Ticket<ChainOut>>);

  impl crate::model::OpModel for TwoReadChain {
    type Item = ChainOut;

    fn poll(
      &mut self,
      cx: &mut crate::model::Cx<'_>,
    ) -> crate::model::Step<Self::Item> {
      let ticket = self.0.get_or_insert_with(|| {
        let fd = crate::api::resource::Resource::cwd();
        cx.chain()
          .read(&fd, Vec::with_capacity(4))
          .read(&fd, Vec::with_capacity(4))
          .submit()
      });
      ticket.poll(cx)
    }
  }

  let (alloc, stats) = TrackingAlloc::new();
  let backend = ScriptedBackend::new();
  let lio = Lio::new_with_allocator(backend.clone(), 4, alloc).unwrap();

  let before_direct = stats.borrow().total_allocs;
  let direct = crate::api::resource::DirectResource::from_fixed_slot(
    // SAFETY: synthetic slot for allocator-tracking unit test.
    unsafe { crate::backend::op::FixedSlot::from_raw(0) },
    lio.downgrade(),
  );
  assert!(stats.borrow().total_allocs > before_direct);
  assert!(direct.is_direct());
  drop(direct);

  let before_chain = stats.borrow().total_allocs;
  let mut fut = std::pin::pin!(
    api::run(TwoReadChain::default()).with_lio(&lio).into_future()
  );
  let mut wcx = Context::from_waker(Waker::noop());
  assert!(fut.as_mut().poll(&mut wcx).is_pending());
  assert!(stats.borrow().total_allocs > before_chain);
  while !backend.in_flight().is_empty() {
    backend.complete_all(0);
    lio.try_run().unwrap();
  }
  let Poll::Ready(((r1, _), (r2, _))) = fut.as_mut().poll(&mut wcx) else {
    panic!("chain should complete");
  };
  assert_eq!(r1.unwrap(), 0);
  assert_eq!(r2.unwrap(), 0);

  let before_handle = stats.borrow().total_allocs;
  let boxed = try_box_in(9u64, lio.alloc_handle()).unwrap();
  assert_eq!(stats.borrow().total_allocs, before_handle + 1);
  drop(boxed);

  drop(lio);
  assert_eq!(stats.borrow().live_bytes, 0);
  assert!(stats.borrow().live.is_empty());
}

#[test]
fn tracked_init_oom_leaves_table_consistent() {
  for fail_at in 1..6 {
    let (alloc, stats) = TrackingAlloc::failing_after(fail_at);
    let handle = AllocHandle::new(alloc).unwrap();
    let mut tracked =
      crate::backend::Tracked::new_in(ScriptedBackend::new(), handle);
    match tracked.init(4) {
      Ok(()) => {
        drop(tracked);
        assert_eq!(stats.borrow().live_bytes, 0);
        break;
      }
      Err(err) => {
        assert_eq!(err.kind(), io::ErrorKind::OutOfMemory);
        stats.borrow_mut().fail_after = None;
        let _ = tracked.arena(0);
        drop(tracked);
        assert_eq!(stats.borrow().live_bytes, 0);
      }
    }
  }
}

#[test]
fn alloc_deque_front_and_pop_back() {
  let (alloc, stats) = TrackingAlloc::new();
  let handle = AllocHandle::new(alloc).unwrap();

  let mut dq = AllocDeque::new_in(handle.clone());
  assert_eq!(dq.front(), None);
  assert_eq!(dq.pop_back(), None);
  dq.push_back(1u32);
  dq.push_back(2);
  dq.push_back(3);
  assert_eq!(dq.front(), Some(&1));
  assert_eq!(dq.pop_back(), Some(3));
  assert_eq!(dq.front(), Some(&1));
  assert_eq!(dq.pop_back(), Some(2));
  assert_eq!(dq.pop_back(), Some(1));
  assert_eq!(dq.front(), None);
  assert_eq!(dq.pop_back(), None);
  drop(dq);

  let mut wrapped =
    AllocDeque::try_with_capacity_in(4, handle.clone()).unwrap();
  for v in 0..3u32 {
    wrapped.push_back(v);
  }
  assert_eq!(wrapped.pop_front(), Some(0));
  assert_eq!(wrapped.pop_front(), Some(1));
  for v in 10..13u32 {
    wrapped.push_back(v);
  }
  assert_eq!(wrapped.front(), Some(&2));
  assert_eq!(wrapped.pop_back(), Some(12));
  assert_eq!(wrapped.pop_back(), Some(11));
  assert_eq!(wrapped.pop_back(), Some(10));
  assert_eq!(wrapped.front(), Some(&2));
  assert_eq!(wrapped.pop_back(), Some(2));
  assert_eq!(wrapped.front(), None);
  assert_eq!(wrapped.pop_back(), None);
  drop(wrapped);

  let mut zst = AllocDeque::new_in(handle.clone());
  assert_eq!(zst.front(), None);
  assert_eq!(zst.pop_back(), None);
  zst.push_back(());
  zst.push_back(());
  assert_eq!(zst.front(), Some(&()));
  assert_eq!(zst.pop_back(), Some(()));
  assert_eq!(zst.pop_back(), Some(()));
  assert_eq!(zst.pop_back(), None);
  drop((zst, handle));

  assert_eq!(stats.borrow().live_bytes, 0);
  assert!(stats.borrow().live.is_empty());
}

#[test]
fn per_op_in_custom_allocator_and_oom() {
  let (alloc, stats) = TrackingAlloc::new();
  let handle = AllocHandle::new(alloc).unwrap();

  let before = stats.borrow().total_allocs;
  let mut table = crate::backend::PerOp::try_new_in(8, handle.clone()).unwrap();
  assert!(stats.borrow().total_allocs > before);
  assert!(table.is_empty());
  let key = OpKey::from_u64(3);
  assert!(table.insert(key, 99u32).is_none());
  assert_eq!(table.get(key), Some(&99));
  assert_eq!(table.take(key), Some(99));
  assert!(table.is_empty());
  drop(table);

  let before_new = stats.borrow().total_allocs;
  let table = crate::backend::PerOp::<u32>::new_in(4, handle.clone());
  assert!(stats.borrow().total_allocs > before_new);
  drop((table, handle));
  assert_eq!(stats.borrow().live_bytes, 0);
  assert!(stats.borrow().live.is_empty());

  let (oom_alloc, oom_stats) = TrackingAlloc::failing_after(1);
  let oom_handle = AllocHandle::new(oom_alloc).unwrap();
  assert!(
    crate::backend::PerOp::<u32>::try_new_in(4, oom_handle.clone()).is_err()
  );
  drop(oom_handle);
  assert_eq!(oom_stats.borrow().live_bytes, 0);
}

struct InitRecorder {
  used_init_in: Rc<Cell<bool>>,
  buf: Vec<u8, AllocHandle>,
}

impl InitRecorder {
  fn new(used_init_in: Rc<Cell<bool>>) -> Self {
    Self { used_init_in, buf: Vec::new_in(AllocHandle::global()) }
  }
}

impl IoBackend for InitRecorder {
  fn init(&mut self, _cap: usize) -> io::Result<()> {
    Ok(())
  }

  fn init_in(&mut self, cap: usize, alloc: AllocHandle) -> io::Result<()> {
    self.used_init_in.set(true);
    self.buf = try_vec_with_capacity_in(cap.max(1), alloc)
      .map_err(|_| io::Error::from(io::ErrorKind::OutOfMemory))?;
    Ok(())
  }

  fn resource_close(&self) -> crate::api::resource::ResourceClose {
    crate::api::resource::ResourceClose::noop()
  }

  fn start(
    &mut self,
    queued: Queued<'_>,
    _step_arena: &mut Arena,
    done: &mut Done<'_>,
  ) -> Started {
    let (started, key, _) = queued.begin();
    // SAFETY: this mock never retains any pointer.
    unsafe { done.complete(key, 0) };
    started
  }

  fn cancel(&mut self, _key: OpKey, _done: &mut Done<'_>) {}

  fn wait(
    &mut self,
    _timeout: Option<Duration>,
    _done: &mut Done<'_>,
  ) -> io::Result<()> {
    Ok(())
  }
}

#[test]
fn io_backend_init_in_forwards_through_tracked_box_and_checked() {
  let (alloc, stats) = TrackingAlloc::new();
  let handle = AllocHandle::new(alloc).unwrap();

  let flag1 = Rc::new(Cell::new(false));
  let mut tracked = crate::backend::Tracked::new_in(
    InitRecorder::new(Rc::clone(&flag1)),
    handle.clone(),
  );
  let before1 = stats.borrow().total_allocs;
  tracked.init(4).unwrap();
  assert!(flag1.get());
  assert!(stats.borrow().total_allocs > before1);
  drop(tracked);

  let flag2 = Rc::new(Cell::new(false));
  let mut boxed: Box<dyn IoBackend, AllocHandle> =
    Box::new_in(InitRecorder::new(Rc::clone(&flag2)), handle.clone());
  let before2 = stats.borrow().total_allocs;
  boxed.init_in(4, handle.clone()).unwrap();
  assert!(flag2.get());
  assert!(stats.borrow().total_allocs > before2);
  drop(boxed);

  let flag3 = Rc::new(Cell::new(false));
  let mut checked =
    crate::backend::testing::Checked::new(InitRecorder::new(Rc::clone(&flag3)));
  let before3 = stats.borrow().total_allocs;
  checked.init_in(4, handle.clone()).unwrap();
  assert!(flag3.get());
  assert!(stats.borrow().total_allocs > before3);
  drop((checked, handle));

  assert_eq!(stats.borrow().live_bytes, 0);
  assert!(stats.borrow().live.is_empty());
}

#[test]
fn stream_items_next_uses_custom_allocator() {
  struct TwoTicks {
    left: u8,
    nop: crate::api::io::Io<crate::api::ops::Nop>,
  }

  impl crate::model::OpStream for TwoTicks {
    type Item = u8;

    fn poll_next(
      &mut self,
      cx: &mut crate::model::Cx<'_>,
    ) -> crate::model::Next<Self::Item> {
      if self.left == 0 {
        return crate::model::Next::End;
      }
      match crate::model::OpModel::poll(&mut self.nop, cx) {
        crate::model::Step::Pending => crate::model::Next::Pending,
        crate::model::Step::Done(_) => {
          let item = self.left;
          self.left -= 1;
          if self.left > 0 {
            self.nop = api::nop();
          }
          crate::model::Next::Item(item)
        }
      }
    }
  }

  let (alloc, stats) = TrackingAlloc::new();
  let lio =
    Lio::new_with_allocator(ScriptedBackend::auto(0), 4, alloc).unwrap();
  let before = stats.borrow().total_allocs;
  let mut stream =
    crate::api::io::IoStream::from_op(TwoTicks { left: 2, nop: api::nop() })
      .with_lio(&lio)
      .start();
  let mut wcx = Context::from_waker(Waker::noop());
  assert!(std::pin::pin!(stream.next()).poll(&mut wcx).is_pending());
  assert!(stats.borrow().total_allocs > before);
  lio.try_run().unwrap();
  lio.try_run().unwrap();
  assert_eq!(
    std::pin::pin!(stream.next()).poll(&mut wcx),
    Poll::Ready(Some(2))
  );
  assert_eq!(
    std::pin::pin!(stream.next()).poll(&mut wcx),
    Poll::Ready(Some(1))
  );
  assert_eq!(std::pin::pin!(stream.next()).poll(&mut wcx), Poll::Ready(None));
  drop((stream, lio));

  assert_eq!(stats.borrow().live_bytes, 0);
  assert!(stats.borrow().live.is_empty());
}

#[test]
fn api_ops_accept_non_send_alloc_handle_buffers() {
  let (alloc, stats) = TrackingAlloc::new();
  let backend = ScriptedBackend::new();
  let lio = Lio::new_with_allocator(backend.clone(), 4, alloc).unwrap();
  let fd = crate::api::resource::Resource::cwd();
  let mut wcx = Context::from_waker(Waker::noop());

  let read_buf = Vec::with_capacity_in(16, lio.alloc_handle());
  let mut read_fut =
    std::pin::pin!(api::read(&fd, read_buf).with_lio(&lio).into_future());
  assert!(read_fut.as_mut().poll(&mut wcx).is_pending());
  backend.complete_all(4);
  lio.try_run().unwrap();
  let Poll::Ready((res, buf)) = read_fut.as_mut().poll(&mut wcx) else {
    panic!("read should complete");
  };
  assert_eq!(res.unwrap(), 4);
  assert_eq!(buf.len(), 4);

  let mut write_fut =
    std::pin::pin!(api::write(&fd, buf).with_lio(&lio).into_future());
  assert!(write_fut.as_mut().poll(&mut wcx).is_pending());
  backend.complete_all(4);
  lio.try_run().unwrap();
  let Poll::Ready((res, buf)) = write_fut.as_mut().poll(&mut wcx) else {
    panic!("write should complete");
  };
  assert_eq!(res.unwrap(), 4);
  drop(buf);
  drop(lio);

  assert_eq!(stats.borrow().live_bytes, 0);
  assert!(stats.borrow().live.is_empty());
}

#[test]
fn io_copy_uses_custom_allocator() {
  let (alloc, stats) = TrackingAlloc::new();
  let backend = ScriptedBackend::new();
  let lio = Lio::new_with_allocator(backend.clone(), 4, alloc).unwrap();
  let src = crate::api::resource::Resource::cwd();
  let dst = crate::api::resource::Resource::cwd();

  let before = stats.borrow().total_allocs;
  let mut fut = std::pin::pin!(
    crate::io::copy_n(&src, &dst, 16).with_lio(&lio).into_future()
  );
  let mut wcx = Context::from_waker(Waker::noop());
  assert!(fut.as_mut().poll(&mut wcx).is_pending());
  assert!(stats.borrow().total_allocs > before);
  backend.complete_all(16);
  lio.try_run().unwrap();
  assert!(fut.as_mut().poll(&mut wcx).is_pending());
  backend.complete_all(16);
  lio.try_run().unwrap();
  let Poll::Ready(res) = fut.as_mut().poll(&mut wcx) else {
    panic!("copy_n should complete");
  };
  assert_eq!(res.unwrap(), 16);
  drop(lio);

  assert_eq!(stats.borrow().live_bytes, 0);
  assert!(stats.borrow().live.is_empty());
}

#[cfg(feature = "high")]
#[test]
fn fs_read_link_and_remove_dir_all_use_custom_allocator() {
  let (alloc, stats) = TrackingAlloc::new();
  let backend = ScriptedBackend::new();
  let lio = Lio::new_with_allocator(backend.clone(), 4, alloc).unwrap();
  let mut wcx = Context::from_waker(Waker::noop());

  let before_link = stats.borrow().total_allocs;
  let mut link_fut = std::pin::pin!(
    crate::fs::read_link("missing").with_lio(&lio).into_future()
  );
  assert!(link_fut.as_mut().poll(&mut wcx).is_pending());
  assert!(stats.borrow().total_allocs > before_link);
  backend.complete_all(-2);
  lio.try_run().unwrap();
  let Poll::Ready(res) = link_fut.as_mut().poll(&mut wcx) else {
    panic!("read_link should complete");
  };
  assert!(res.is_err());

  let before_rm = stats.borrow().total_allocs;
  let path = std::ffi::CString::new("missing").unwrap();
  let mut rm_fut = std::pin::pin!(
    crate::fs::remove_dir_all(path).with_lio(&lio).into_future()
  );
  assert!(rm_fut.as_mut().poll(&mut wcx).is_pending());
  backend.complete_all(999);
  lio.try_run().unwrap();
  assert!(rm_fut.as_mut().poll(&mut wcx).is_pending());
  assert!(stats.borrow().total_allocs > before_rm);
  backend.complete_all(-2);
  lio.try_run().unwrap();
  let Poll::Ready(res) = rm_fut.as_mut().poll(&mut wcx) else {
    panic!("remove_dir_all should complete");
  };
  assert!(res.is_err());

  drop(lio);
  assert_eq!(stats.borrow().live_bytes, 0);
  assert!(stats.borrow().live.is_empty());
}

#[cfg(all(feature = "backend_impls", not(miri)))]
#[test]
fn default_backend_uses_custom_allocator() {
  let (alloc, stats) = TrackingAlloc::new();
  let lio = Lio::with_allocator(16, alloc).unwrap();
  assert!(stats.borrow().total_allocs > 0);

  let mut fut = std::pin::pin!(api::nop().with_lio(&lio).into_future());
  let mut wcx = Context::from_waker(Waker::noop());
  let res = match fut.as_mut().poll(&mut wcx) {
    Poll::Ready(res) => res,
    Poll::Pending => {
      lio.try_run().unwrap();
      let Poll::Ready(res) = fut.as_mut().poll(&mut wcx) else {
        panic!("nop should complete");
      };
      res
    }
  };
  assert!(res.is_ok());

  drop(lio);
  assert_eq!(stats.borrow().live_bytes, 0);
  assert!(stats.borrow().live.is_empty());
}

#[cfg(all(unix, feature = "backend_impls", not(miri)))]
#[test]
fn poller_pipe_io_routes_backend_allocations_through_custom_allocator() {
  use std::io::Write;
  use std::os::fd::OwnedFd;

  let (alloc, stats) = TrackingAlloc::new();
  let lio =
    Lio::new_with_allocator(crate::backend::impls::Poller::new(), 16, alloc)
      .unwrap();

  let (rx, mut tx) = io::pipe().unwrap();
  let reader = crate::api::resource::Resource::from(OwnedFd::from(rx));

  let before_io = stats.borrow().total_allocs;
  let mut read_fut = std::pin::pin!(
    api::read(&reader, vec![0u8; 4]).with_lio(&lio).into_future()
  );
  let mut wcx = Context::from_waker(Waker::noop());
  assert!(read_fut.as_mut().poll(&mut wcx).is_pending());
  assert!(stats.borrow().total_allocs > before_io);

  tx.write_all(b"ping").unwrap();
  lio.run_timeout(Duration::from_secs(1)).unwrap();
  let Poll::Ready((res, buf)) = read_fut.as_mut().poll(&mut wcx) else {
    panic!("pipe read should complete");
  };
  assert_eq!(res.unwrap(), 4);
  assert_eq!(&buf[..4], b"ping");

  drop((reader, tx, lio));
  assert_eq!(stats.borrow().live_bytes, 0);
  assert!(stats.borrow().live.is_empty());
}
