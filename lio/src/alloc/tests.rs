use std::alloc::{AllocError, Allocator, Global, Layout};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ptr::NonNull;
use std::rc::Rc;

use super::*;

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
fn lio_driver_and_ops_use_custom_allocator_and_free_everything() {
  use crate::api;
  use crate::backend::checked::Checked;
  use crate::backend::sys::{CapFlags, Caps, FileMode, OpMask, OpenFlags};
  use crate::backend::testing::ScriptedBackend;
  use crate::handle::{DirHandle, Handle};
  use crate::{Lio, LioConfig, chain, io};

  let (alloc, stats) = TrackingAlloc::new();
  let caps = Caps {
    flags: CapFlags::LINKED_SQES | CapFlags::FIXED_FILES,
    max_chain_len: 4,
    chain_ops: OpMask::OPEN_AT | OpMask::READ | OpMask::CLOSE_FIXED,
    fixed_files: 4,
    ..Caps::NONE
  };
  let backend = ScriptedBackend::auto(Ok(4)).with_caps(caps);
  let lio = Lio::new_with_allocator(Checked::new(backend), 8, alloc).unwrap();
  assert!(stats.borrow().live_bytes > 0);

  let a = lio.alloc();
  let path = api::CPath::new_in(b"custom.bin", a.clone()).unwrap();
  let buf = Vec::<u8, AllocHandle>::with_capacity_in(16, a.clone());
  let chain_op = chain().with_handle_in(
    a,
    api::openat(&DirHandle::cwd(), path, OpenFlags::READ, FileMode::empty()),
    |file, c| {
      c.push(api::read_at(&file, buf, 0)).push(api::close(file)).build()
    },
  );
  let (open_res, (read_res, out_buf), close_res) =
    lio.block_on(chain_op).unwrap();
  open_res.unwrap();
  assert_eq!(read_res.unwrap(), 4);
  assert_eq!(out_buf.len(), 4);
  close_res.unwrap();
  drop(out_buf);

  let copied = lio
    .block_on(io::copy_n(&Handle::stdin(), &Handle::stdout(), 8))
    .unwrap()
    .unwrap();
  assert_eq!(copied, 8);

  drop(lio);
  assert_eq!(stats.borrow().live_bytes, 0);
  assert!(stats.borrow().live.is_empty());

  for budget in 0..8 {
    let (failing, fstats) = TrackingAlloc::failing_after(budget);
    let res = Lio::new_with_config(
      ScriptedBackend::new(),
      LioConfig::with_capacity(4),
      failing,
    );
    assert!(res.is_err());
    assert_eq!(fstats.borrow().live_bytes, 0);
  }
}
