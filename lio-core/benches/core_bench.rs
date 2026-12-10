#![allow(
  clippy::print_stdout,
  clippy::unwrap_used,
  clippy::expect_used,
  clippy::too_many_lines,
  clippy::cast_precision_loss
)]

extern crate alloc;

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

static GLOBAL_ALLOC: StaticAlloc<Global> = StaticAlloc::new(Global);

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

fn bench(name: &str, iters: u64, mut f: impl FnMut()) {
  f();
  let start = Instant::now();
  for _ in 0..iters {
    f();
  }
  let elapsed = start.elapsed();
  let per_iter_ns = elapsed.as_nanos() as f64 / iters as f64;
  println!(
    "{name:<36} {per_iter_ns:>10.1} ns/iter  ({iters} iters, {elapsed:.2?})"
  );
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
  println!("=== lio-core benchmarks ===");
  bench("group_drop_2000", 5, || bench_group_drop(2000, false));
  bench("group_cancel_2000", 5, || bench_group_drop(2000, true));
  bench("driver_cancel_queued_1000", 20, || bench_driver_cancel_queued(1000));
  bench("nop_submit_complete_10000", 20, || bench_nop_roundtrip(10_000));
  bench("batch_64_x_200", 20, || bench_batch_64(200));
  bench("clock_schedule_pop_2000", 50, || bench_clock_schedule_pop(2000));
  bench("clock_next_deadline_100k", 20, || bench_clock_next_deadline(100_000));
  bench("alloc_handle_clone_1m", 20, || bench_alloc_handle_clone(1_000_000));
}
