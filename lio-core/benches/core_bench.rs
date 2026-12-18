#![allow(
  clippy::print_stdout,
  clippy::unwrap_used,
  clippy::expect_used,
  clippy::too_many_lines,
  clippy::cast_precision_loss
)]

extern crate alloc;

#[cfg(not(feature = "hotpath-alloc"))]
use alloc::alloc::Global;
use alloc::vec::Vec;
use core::hint::black_box;
use core::time::Duration;
use std::time::Instant;

use lio_core::alloc::{AllocHandle, StaticAlloc};
use lio_core::api::{self, ops};
use lio_core::backend::{
  Completions, Cqe, IoBackend, OpId, RawCloseFn, Submission,
};
use lio_core::model::{Cx, OpModel, Step};
use lio_core::sync::{ChildId, Group, batch};
use lio_core::time::{Clock, Instant as CoreInstant};
use lio_core::{Io, Lio, Result};

#[cfg(feature = "hotpath-alloc")]
#[global_allocator]
static HOTPATH_ALLOCATOR: hotpath::CountingAllocator =
  hotpath::CountingAllocator::new();

#[cfg(feature = "hotpath-alloc")]
mod alloc_tracking {
  use alloc::alloc::Global;
  use core::alloc::{AllocError, Allocator, Layout};
  use core::cell::Cell;
  use core::ptr::NonNull;

  thread_local! {
    static COUNT: Cell<u64> = const { Cell::new(0) };
    static BYTES: Cell<u64> = const { Cell::new(0) };
  }

  /// Counts allocations routed through `lio_core`'s `AllocHandle` so `hotpath`'s
  /// own event-queue allocations and harness buffers cannot skew per-benchmark
  /// counts.
  pub struct CoreCountingAlloc;

  #[inline]
  fn record(bytes: usize) {
    let _ = COUNT.try_with(|c| c.set(c.get().wrapping_add(1)));
    let _ = BYTES.try_with(|b| b.set(b.get().wrapping_add(bytes as u64)));
  }

  // SAFETY: Delegates directly to `Global` without altering pointers or layouts.
  unsafe impl Allocator for CoreCountingAlloc {
    fn allocate(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
      record(layout.size());
      Global.allocate(layout)
    }

    fn allocate_zeroed(
      &self,
      layout: Layout,
    ) -> Result<NonNull<[u8]>, AllocError> {
      record(layout.size());
      Global.allocate_zeroed(layout)
    }

    unsafe fn deallocate(&self, ptr: NonNull<u8>, layout: Layout) {
      // SAFETY: Forwarded with caller's pointer/layout contract intact.
      unsafe { Global.deallocate(ptr, layout) }
    }

    unsafe fn grow(
      &self,
      ptr: NonNull<u8>,
      old_layout: Layout,
      new_layout: Layout,
    ) -> Result<NonNull<[u8]>, AllocError> {
      record(new_layout.size());
      // SAFETY: Forwarded with caller's contract intact.
      unsafe { Global.grow(ptr, old_layout, new_layout) }
    }

    unsafe fn grow_zeroed(
      &self,
      ptr: NonNull<u8>,
      old_layout: Layout,
      new_layout: Layout,
    ) -> Result<NonNull<[u8]>, AllocError> {
      record(new_layout.size());
      // SAFETY: Forwarded with caller's contract intact.
      unsafe { Global.grow_zeroed(ptr, old_layout, new_layout) }
    }

    unsafe fn shrink(
      &self,
      ptr: NonNull<u8>,
      old_layout: Layout,
      new_layout: Layout,
    ) -> Result<NonNull<[u8]>, AllocError> {
      // SAFETY: Forwarded with caller's contract intact.
      unsafe { Global.shrink(ptr, old_layout, new_layout) }
    }
  }

  pub fn snapshot() -> (u64, u64) {
    (COUNT.with(Cell::get), BYTES.with(Cell::get))
  }
}

#[cfg(feature = "hotpath-alloc")]
static GLOBAL_ALLOC: StaticAlloc<alloc_tracking::CoreCountingAlloc> =
  StaticAlloc::new(alloc_tracking::CoreCountingAlloc);
#[cfg(not(feature = "hotpath-alloc"))]
static GLOBAL_ALLOC: StaticAlloc<Global> = StaticAlloc::new(Global);

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn thread_cpu_time_ns() -> Option<u128> {
  #[repr(C)]
  struct Timespec {
    tv_sec: i64,
    tv_nsec: i64,
  }

  #[cfg(target_os = "macos")]
  const CLOCK_THREAD_CPUTIME_ID: i32 = 16;
  #[cfg(target_os = "linux")]
  const CLOCK_THREAD_CPUTIME_ID: i32 = 3;

  unsafe extern "C" {
    fn clock_gettime(clk_id: i32, tp: *mut Timespec) -> i32;
  }

  let mut ts = Timespec { tv_sec: 0, tv_nsec: 0 };
  // SAFETY: `ts` is a valid, properly aligned, writable `Timespec`.
  let rc = unsafe { clock_gettime(CLOCK_THREAD_CPUTIME_ID, &raw mut ts) };
  if rc != 0 || ts.tv_sec < 0 || ts.tv_nsec < 0 {
    return None;
  }
  Some(
    u128::try_from(ts.tv_sec).ok()? * 1_000_000_000
      + u128::try_from(ts.tv_nsec).ok()?,
  )
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
const fn thread_cpu_time_ns() -> Option<u128> {
  None
}

struct InstantBackend {
  now: CoreInstant,
}

impl InstantBackend {
  fn new() -> Self {
    Self { now: CoreInstant::ZERO }
  }
}

impl IoBackend for InstantBackend {
  fn init(&mut self, _cap: usize, _alloc: AllocHandle) -> Result<()> {
    Ok(())
  }

  fn now(&self) -> CoreInstant {
    self.now
  }

  fn raw_close(&self) -> RawCloseFn {
    RawCloseFn::noop()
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

struct DeferredBackend {
  now: CoreInstant,
  pending: Vec<OpId>,
}

impl DeferredBackend {
  fn new() -> Self {
    Self { now: CoreInstant::ZERO, pending: Vec::new() }
  }
}

impl IoBackend for DeferredBackend {
  fn init(&mut self, _cap: usize, _alloc: AllocHandle) -> Result<()> {
    Ok(())
  }

  fn now(&self) -> CoreInstant {
    self.now
  }

  fn raw_close(&self) -> RawCloseFn {
    RawCloseFn::noop()
  }

  fn submit(
    &mut self,
    batch: &[Submission<'_>],
    _done: &mut Completions<'_>,
  ) -> Result<()> {
    for sub in batch {
      self.pending.push(sub.id);
    }
    Ok(())
  }

  fn wait(
    &mut self,
    _timeout: Option<Duration>,
    done: &mut Completions<'_>,
  ) -> Result<()> {
    for id in self.pending.drain(..) {
      done.push(Cqe::ok(id, 0));
    }
    Ok(())
  }

  fn cancel(&mut self, id: OpId, done: &mut Completions<'_>) {
    if let Some(pos) = self.pending.iter().position(|p| *p == id) {
      self.pending.swap_remove(pos);
      done.push(Cqe::err(id, lio_core::Error::cancelled()));
    }
  }
}

struct BenchSample {
  name: &'static str,
  iters: u64,
  ops_per_iter: u64,
  total_ns: u128,
  ns_per_iter: f64,
  cpu_ns_per_iter: Option<f64>,
  throughput_ops_per_sec: f64,
  allocs_per_iter: Option<f64>,
  alloc_bytes_per_iter: Option<f64>,
}

fn bench(
  name: &'static str,
  iters: u64,
  ops_per_iter: u64,
  json: bool,
  samples: &mut Vec<BenchSample>,
  mut f: impl FnMut(),
) {
  f();
  #[cfg(feature = "hotpath-alloc")]
  let (mut total_allocs, mut total_bytes) = (0u64, 0u64);
  let start_cpu = thread_cpu_time_ns();
  let start = Instant::now();
  for _ in 0..iters {
    #[cfg(feature = "hotpath")]
    hotpath::measure_block!(name, {
      #[cfg(feature = "hotpath-alloc")]
      let (sa, sb) = alloc_tracking::snapshot();
      f();
      #[cfg(feature = "hotpath-alloc")]
      {
        let (ea, eb) = alloc_tracking::snapshot();
        total_allocs += ea.saturating_sub(sa);
        total_bytes += eb.saturating_sub(sb);
      }
    });
    #[cfg(not(feature = "hotpath"))]
    f();
  }
  let elapsed = start.elapsed();
  let end_cpu = thread_cpu_time_ns();

  let total_ns = elapsed.as_nanos();
  let per_iter_ns = total_ns as f64 / iters as f64;
  let cpu_ns_per_iter = match (start_cpu, end_cpu) {
    (Some(s), Some(e)) => Some(e.saturating_sub(s) as f64 / iters as f64),
    _ => None,
  };
  let total_ops = ops_per_iter as f64 * iters as f64;
  let throughput_ops_per_sec = if total_ns > 0 {
    total_ops * 1_000_000_000.0 / total_ns as f64
  } else {
    0.0
  };
  #[cfg(feature = "hotpath-alloc")]
  let (allocs_per_iter, alloc_bytes_per_iter) = (
    Some(total_allocs as f64 / iters as f64),
    Some(total_bytes as f64 / iters as f64),
  );
  #[cfg(not(feature = "hotpath-alloc"))]
  let (allocs_per_iter, alloc_bytes_per_iter) = (None, None);

  if json {
    samples.push(BenchSample {
      name,
      iters,
      ops_per_iter,
      total_ns,
      ns_per_iter: per_iter_ns,
      cpu_ns_per_iter,
      throughput_ops_per_sec,
      allocs_per_iter,
      alloc_bytes_per_iter,
    });
  } else {
    let cpu_str = cpu_ns_per_iter
      .map_or_else(|| "n/a".to_owned(), |c| format!("{c:>10.1} cpu_ns"));
    let mops = throughput_ops_per_sec / 1_000_000.0;
    if let (Some(a), Some(b)) = (allocs_per_iter, alloc_bytes_per_iter) {
      println!(
        "{name:<30} {per_iter_ns:>10.1} ns/iter  {cpu_str}  {mops:>8.2} Mops/s  {a:>8.1} allocs  {b:>10.0} B  ({iters} iters, {elapsed:.2?})"
      );
    } else {
      println!(
        "{name:<30} {per_iter_ns:>10.1} ns/iter  {cpu_str}  {mops:>8.2} Mops/s  ({iters} iters, {elapsed:.2?})"
      );
    }
  }
}

struct GroupDropModel {
  n: usize,
  cancel_each: bool,
  group: Group<ops::Nop>,
  ids: Vec<ChildId>,
  spawned: bool,
}

impl OpModel for GroupDropModel {
  type Item = ();

  fn poll<'a>(&mut self, mut cx: Cx<'a>) -> Step<'a, Self::Item> {
    if !self.spawned {
      self.spawned = true;
      for _ in 0..self.n {
        if let Ok(id) = self.group.try_push(&mut cx, api::nop().into_model()) {
          self.ids.push(id);
        }
      }
      return Step::Pending(cx.park());
    }
    if self.cancel_each {
      let ids = core::mem::take(&mut self.ids);
      for id in ids {
        self.group.cancel(id);
      }
    }
    Step::Done((), cx)
  }
}

fn bench_group_drop(n: usize, cancel_each: bool) {
  let alloc = GLOBAL_ALLOC.handle();
  let lio =
    Lio::new_with_allocator(DeferredBackend::new(), n + 16, alloc).unwrap();
  let rx = Io::new(GroupDropModel {
    n,
    cancel_each,
    group: Group::new(),
    ids: Vec::with_capacity(n),
    spawned: false,
  })
  .with_lio(&lio)
  .send_local();
  lio.try_run().unwrap();
  lio.run_timeout(Duration::ZERO).unwrap();
  lio.try_run().unwrap();
  black_box(rx.try_recv());
}

fn bench_nop_roundtrip(count: usize) {
  let alloc = GLOBAL_ALLOC.handle();
  let lio = Lio::new_with_allocator(InstantBackend::new(), 64, alloc).unwrap();
  for _ in 0..count {
    let rx = api::nop().with_lio(&lio).send_local();
    black_box(rx.try_recv());
  }
}

fn bench_batch_64(rounds: usize) {
  let alloc = GLOBAL_ALLOC.handle();
  let lio = Lio::new_with_allocator(DeferredBackend::new(), 128, alloc.clone())
    .unwrap();
  for _ in 0..rounds {
    let mut ops_vec = Vec::with_capacity_in(64, alloc.clone());
    for _ in 0..64 {
      ops_vec.push(api::nop());
    }
    let rx = batch(ops_vec).with_lio(&lio).send_local();
    lio.run_timeout(Duration::ZERO).unwrap();
    black_box(rx.try_recv());
  }
}

fn bench_driver_cancel_queued(n: usize) {
  let alloc = GLOBAL_ALLOC.handle();
  let lio =
    Lio::new_with_allocator(DeferredBackend::new(), n + 16, alloc).unwrap();
  let mut rxs = Vec::with_capacity(n);
  for _ in 0..n {
    rxs.push(api::nop().with_lio(&lio).send_local());
  }
  drop(rxs);
  drop(lio);
}

fn bench_clock_schedule_pop(n: usize) {
  let alloc = GLOBAL_ALLOC.handle();
  let mut clock = Clock::with_capacity_in(n, alloc).unwrap();
  for i in 0..n {
    let delay_ms = ((i * 37) % 10_000 + 1) as u64;
    clock.schedule(i as u64, Duration::from_millis(delay_ms));
  }
  let _ = black_box(clock.next_deadline());
  clock.advance_by(20_000);
  let mut fired = 0usize;
  for id in clock.poll_expired() {
    black_box(id);
    fired += 1;
  }
  assert_eq!(fired, n);
}

fn bench_clock_next_deadline(iters: usize) {
  let alloc = GLOBAL_ALLOC.handle();
  let mut clock = Clock::with_capacity_in(1024, alloc).unwrap();
  for i in 0..1000u64 {
    let delay_ms = (i * 73) % 500_000 + 50;
    clock.schedule(i, Duration::from_millis(delay_ms));
  }
  for _ in 0..iters {
    black_box(clock.next_deadline());
  }
}

fn bench_alloc_handle_clone(iters: usize) {
  let handle = GLOBAL_ALLOC.handle();
  for _ in 0..iters {
    let c = black_box(&handle).clone();
    black_box(c);
  }
}

fn main() {
  let mut json = false;
  let mut hotpath_output: Option<std::path::PathBuf> = None;
  let mut hotpath_format: Option<String> = None;
  let mut args = std::env::args().skip(1);
  while let Some(arg) = args.next() {
    match arg.as_str() {
      "--json" => json = true,
      "--hotpath-output" => {
        hotpath_output = args.next().map(std::path::PathBuf::from);
      }
      "--hotpath-format" => {
        hotpath_format = args.next();
      }
      _ => {}
    }
  }
  if hotpath_output.is_none() {
    hotpath_output = std::env::var_os("HOTPATH_OUTPUT_PATH")
      .filter(|v| !v.is_empty())
      .map(std::path::PathBuf::from);
  }

  #[cfg(feature = "hotpath")]
  let _hotpath_guard = if !json || hotpath_output.is_some() {
    let format = hotpath_format.as_deref().map_or_else(
      || {
        if hotpath_output.is_some() {
          hotpath::Format::JsonPretty
        } else {
          hotpath::Format::Table
        }
      },
      |s| s.parse::<hotpath::Format>().expect("invalid --hotpath-format"),
    );
    let mut builder = hotpath::HotpathGuardBuilder::new("core_bench::main")
      .percentiles(&[50.0, 95.0, 99.0])
      .format(format);
    if let Some(ref path) = hotpath_output {
      if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
      {
        let _ = std::fs::create_dir_all(parent);
      }
      builder = builder.output_path(path);
    }
    Some(builder.build())
  } else {
    None
  };
  #[cfg(not(feature = "hotpath"))]
  let _ = (&hotpath_output, &hotpath_format);

  let mut samples = Vec::new();
  if !json {
    println!("=== lio-core benchmarks ===");
  }
  bench("group_drop_2000", 5, 2000, json, &mut samples, || {
    bench_group_drop(2000, false);
  });
  bench("group_cancel_2000", 5, 2000, json, &mut samples, || {
    bench_group_drop(2000, true);
  });
  bench("driver_cancel_queued_1000", 20, 1000, json, &mut samples, || {
    bench_driver_cancel_queued(1000);
  });
  bench("nop_submit_complete_10000", 20, 10_000, json, &mut samples, || {
    bench_nop_roundtrip(10_000);
  });
  bench("batch_64_x_200", 20, 64 * 200, json, &mut samples, || {
    bench_batch_64(200);
  });
  bench("clock_schedule_pop_2000", 50, 2000, json, &mut samples, || {
    bench_clock_schedule_pop(2000);
  });
  bench("clock_next_deadline_100k", 20, 100_000, json, &mut samples, || {
    bench_clock_next_deadline(100_000);
  });
  bench("alloc_handle_clone_1m", 20, 1_000_000, json, &mut samples, || {
    bench_alloc_handle_clone(1_000_000);
  });
  if json {
    print!("{{\"benchmarks\":[");
    for (idx, s) in samples.iter().enumerate() {
      if idx > 0 {
        print!(",");
      }
      print!(
        "{{\"name\":\"{}\",\"iters\":{},\"ops_per_iter\":{},\"total_ns\":{},\"ns_per_iter\":{:.3},\"throughput_ops_per_sec\":{:.3}",
        s.name,
        s.iters,
        s.ops_per_iter,
        s.total_ns,
        s.ns_per_iter,
        s.throughput_ops_per_sec
      );
      if let Some(cpu_ns) = s.cpu_ns_per_iter {
        print!(",\"cpu_ns_per_iter\":{cpu_ns:.3}");
      }
      if let Some(allocs) = s.allocs_per_iter {
        print!(",\"allocs_per_iter\":{allocs:.3}");
      }
      if let Some(bytes) = s.alloc_bytes_per_iter {
        print!(",\"alloc_bytes_per_iter\":{bytes:.3}");
      }
      print!("}}");
    }
    println!("]}}");
  }
}
