//! Every legal ordering of lifecycle events, for two operations, up to a
//! bounded number of steps.
//!
//! Random scripts (see `lio_model_tests`) find the common cases; this walks
//! all of the small ones: each pairing of consumer kinds, at a capacity
//! that makes the second op wait and one that does not, through every
//! interleaving of submit, complete (ok or error), drop, poll, run, time
//! steps and dropping the driver. Each sequence is replayed on a fresh
//! driver over `Checked<ScriptedBackend>`, so the contract checks, the
//! driver's assertions and the backend's buffer poisoning run throughout.
//!
//! Depth is `LIO_LIFECYCLE_DEPTH` (default 6). Under Miri every replay is
//! thousands of times slower, so the test only runs there when the depth
//! is set explicitly (the deep workflow does).

use crate::ready;
use std::cell::RefCell;
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::task::{Context, Waker};
use std::time::Duration;

use crate::Lio;
use crate::api::resource::Resource;
use crate::api::{Io, IoStream};
use crate::backend::op::Op;
use crate::backend::testing::{Checked, ScriptedBackend};
use crate::driver::Kernel;
use crate::model::{Cx, Next, OpModel, OpStream, Ticket};

/// A stream ends after this many items, or at its first error.
const STREAM_ITEMS: u32 = 3;
/// How many rounds `finish` drives a run before it calls it stuck. A round
/// finishes a step of every op, and no op takes more than a few.
const ROUNDS_MAX: usize = 16;
const EIO: isize = -5;

/// Logs its tag when dropped.
struct DropLog {
  tag: u32,
  drops: Arc<Mutex<Vec<u32>>>,
}

impl Drop for DropLog {
  fn drop(&mut self) {
    self.drops.lock().unwrap().push(self.tag);
  }
}

impl Cx<'_> {
  /// An op whose submission carries its tag. `log`, when present, is
  /// dropped with the op's memory.
  fn tagged(&mut self, tag: u32, log: Option<DropLog>) -> Ticket<(u32, isize)> {
    self.submit(
      (tag, log),
      |(tag, _)| {
        action_io!(Op::Listen {
          fd: crate::backend::op::OpFd::Os(Resource::stdin()),
          backlog: *tag as i32,
        })
      },
      |(tag, _), completion| (*tag, completion.result()),
    )
  }
}

leaf!(
  /// An op whose submissions carry its tag, and which logs being dropped
  /// when run on its own. A stream logs its own drop.
  [] struct Tagged(tag: u32, log: Option<DropLog>) -> (u32, isize) = cx.tagged
);

/// One tagged op after another: every result is an item.
struct TaggedStream {
  tag: u32,
  completions: u32,
  step: Tagged,
  ended: bool,
  _log: DropLog,
}

impl OpStream for TaggedStream {
  type Item = (u32, isize);

  fn poll_next(&mut self, cx: &mut Cx<'_>) -> Next<Self::Item> {
    if self.ended {
      return Next::End;
    }
    let item = ready!(self.step.poll(cx));
    self.completions += 1;
    if item.1 >= 0 && self.completions < STREAM_ITEMS {
      self.step = Tagged::new(self.tag, None);
    } else {
      self.ended = true;
    }
    Next::Item(item)
  }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
  Callback,
  Future,
  Stream,
  Sleep,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Event {
  Submit(usize),
  Complete(usize, bool),
  Drop(usize),
  Poll,
  Run,
  Advance,
  DropDriver,
}

#[derive(Debug, PartialEq)]
enum Delivered {
  Io(isize),
  Slept,
}

type Pending = Pin<Box<dyn Future<Output = ()>>>;

#[derive(Default)]
struct OpState {
  submitted: bool,
  consumer: Option<Pending>,
  dropped: bool,
  /// Results the backend reported for this op, in order.
  results: Vec<isize>,
  delivered: Rc<RefCell<Vec<Delivered>>>,
  /// Backend ids of this op that were in flight when it was dropped.
  in_flight_at_drop: Vec<u64>,
  /// How many submissions it had made when it was dropped.
  pushed_at_drop: Option<usize>,
}

struct Harness {
  kinds: Vec<Kind>,
  backend: Kernel,
  lio: Option<Lio>,
  ops: Vec<OpState>,
  drops: Arc<Mutex<Vec<u32>>>,
  /// The op each registration id belongs to.
  owner: HashMap<u64, usize>,
}

impl Harness {
  fn new(kinds: &[Kind], cap: usize) -> Self {
    let backend = ScriptedBackend::new();
    let lio =
      Lio::new_with_backend(Checked::new(backend.clone()), cap).unwrap();
    crate::time::pause(&lio);
    Self {
      kinds: kinds.to_vec(),
      backend,
      lio: Some(lio),
      ops: kinds.iter().map(|_| OpState::default()).collect(),
      drops: Arc::default(),
      owner: HashMap::new(),
    }
  }

  /// Records the op behind every id the backend holds. Every submission is
  /// in flight right after the event that made it, since only `Complete`
  /// finishes one.
  fn observe(&mut self) {
    for id in self.backend.in_flight() {
      if let Some(Op::Listen { backlog, .. }) = self.backend.op(id) {
        self.owner.entry(id).or_insert(backlog as usize);
      }
    }
  }

  /// Submissions op `index` has made so far. Every step of an op is
  /// pushed under its registration's id, so count pushes, not ids.
  fn pushed(&self, index: usize) -> usize {
    let pushed = self.backend.pushed();
    pushed.iter().filter(|id| self.owner.get(id) == Some(&index)).count()
  }

  fn lio(&self) -> &Lio {
    self.lio.as_ref().expect("driver still alive")
  }

  /// Backend ids in flight for op `index`.
  fn in_flight(&self, index: usize) -> Vec<u64> {
    self
      .backend
      .in_flight()
      .into_iter()
      .filter(|&id| {
        matches!(self.backend.op(id), Some(Op::Listen { backlog, .. }) if backlog as usize == index)
      })
      .collect()
  }

  fn log(&self, index: usize) -> DropLog {
    DropLog { tag: index as u32, drops: self.drops.clone() }
  }

  fn tagged(&self, index: usize) -> Tagged {
    Tagged::new(index as u32, Some(self.log(index)))
  }

  fn tagged_stream(&self, index: usize) -> TaggedStream {
    TaggedStream {
      tag: index as u32,
      completions: 0,
      step: Tagged::new(index as u32, None),
      ended: false,
      _log: self.log(index),
    }
  }

  fn events(&self, last: Option<Event>) -> Vec<Event> {
    if self.lio.is_none() {
      return Vec::new();
    }
    let mut events = Vec::new();
    for (index, op) in self.ops.iter().enumerate() {
      if !op.submitted {
        events.push(Event::Submit(index));
      }
      if !self.in_flight(index).is_empty() {
        events.push(Event::Complete(index, true));
        events.push(Event::Complete(index, false));
      }
      if op.consumer.is_some() {
        events.push(Event::Drop(index));
      }
    }
    let held = self.ops.iter().any(|op| op.consumer.is_some());
    let sleeping = self
      .ops
      .iter()
      .zip(&self.kinds)
      .any(|(op, kind)| op.submitted && *kind == Kind::Sleep);
    for (event, possible) in [
      (Event::Poll, held),
      (Event::Run, true),
      (Event::Advance, sleeping),
      (Event::DropDriver, true),
    ] {
      if possible && last != Some(event) {
        events.push(event);
      }
    }
    events
  }

  fn apply(&mut self, event: Event) {
    match event {
      Event::Submit(index) => self.submit(index),
      Event::Complete(index, ok) => {
        let id = self.in_flight(index)[0];
        let result = if ok { 0 } else { EIO };
        self.ops[index].results.push(result);
        self.backend.complete(id, result);
      }
      Event::Drop(index) => {
        let in_flight = self.in_flight(index);
        let pushed = self.pushed(index);
        let op = &mut self.ops[index];
        op.in_flight_at_drop = in_flight;
        op.pushed_at_drop = Some(pushed);
        op.dropped = true;
        drop(op.consumer.take());
      }
      Event::Poll => self.poll(),
      Event::Run => {
        self.lio().try_run().unwrap();
      }
      Event::Advance => self.lio().advance_time_by_ticks(1_000),
      Event::DropDriver => {
        for op in &mut self.ops {
          if op.consumer.is_some() {
            op.dropped = true;
          }
          drop(op.consumer.take());
        }
        self.lio = None;
      }
    }
    self.observe();
    self.check_deliveries();
  }

  fn submit(&mut self, index: usize) {
    let lio = self.lio().clone();
    let delivered = self.ops[index].delivered.clone();
    let consumer: Option<Pending> = match self.kinds[index] {
      Kind::Callback => {
        Io::from_op(self.tagged(index)).with_lio(&lio).when_done(
          move |(_, result)| delivered.borrow_mut().push(Delivered::Io(result)),
        );
        None
      }
      Kind::Future => {
        let io = Io::from_op(self.tagged(index)).with_lio(&lio);
        Some(Box::pin(async move {
          let (_, result) = io.await;
          delivered.borrow_mut().push(Delivered::Io(result));
        }))
      }
      Kind::Stream => {
        let mut stream =
          IoStream::from_op(self.tagged_stream(index)).with_lio(&lio).start();
        Some(Box::pin(async move {
          while let Some((_, result)) = stream.next().await {
            delivered.borrow_mut().push(Delivered::Io(result));
          }
        }))
      }
      Kind::Sleep => {
        let sleep = crate::api::sleep(Duration::from_millis(5)).with_lio(&lio);
        Some(Box::pin(async move {
          sleep.await.unwrap();
          delivered.borrow_mut().push(Delivered::Slept);
        }))
      }
    };
    let op = &mut self.ops[index];
    op.submitted = true;
    op.consumer = consumer;
    self.poll();
  }

  fn poll(&mut self) {
    let mut cx = Context::from_waker(Waker::noop());
    for op in &mut self.ops {
      if let Some(consumer) = &mut op.consumer
        && consumer.as_mut().poll(&mut cx).is_ready()
      {
        op.consumer = None;
      }
    }
  }

  /// Every op delivered a prefix of what the backend reported for it.
  fn check_deliveries(&self) {
    for (index, (op, kind)) in self.ops.iter().zip(&self.kinds).enumerate() {
      let delivered = op.delivered.borrow();
      match kind {
        Kind::Sleep => assert!(delivered.len() <= 1, "op {index} slept twice"),
        Kind::Callback | Kind::Future => {
          assert!(delivered.len() <= 1, "op {index} delivered twice");
        }
        Kind::Stream => {}
      }
      for (n, item) in delivered.iter().enumerate() {
        if let Delivered::Io(result) = item {
          assert_eq!(
            op.results.get(n),
            Some(result),
            "op {index} item {n} is not what the backend reported"
          );
        }
      }
    }
  }

  /// Completes what is in flight, runs the driver, lets time pass and polls
  /// every consumer, round after round, until nothing is in flight and
  /// every consumer is done.
  fn drive_to_idle(&mut self) {
    for _ in 0..ROUNDS_MAX {
      for index in 0..self.ops.len() {
        for id in self.in_flight(index) {
          self.ops[index].results.push(0);
          self.backend.complete(id, 0);
        }
      }
      self.lio().try_run().unwrap();
      self.lio().advance_time_by_ticks(1_000);
      self.poll();
      self.observe();
      self.check_deliveries();
      let idle = self.backend.in_flight().is_empty()
        && self.ops.iter().all(|op| op.consumer.is_none());
      if idle {
        return;
      }
    }
    panic!("still running after {ROUNDS_MAX} rounds");
  }

  /// Drives everything still running to the end, then checks what each
  /// op delivered, that every op model was dropped exactly once, that the
  /// backend was asked to cancel what was dropped mid-flight, and that
  /// every slot is free.
  fn finish(mut self) {
    // Once the driver is gone nothing more completes, by design: only what
    // was delivered before, and the drops, can be checked.
    let driver_dropped = self.lio.is_none();
    if !driver_dropped {
      self.drive_to_idle();
      let lio = self.lio.take().unwrap();
      lio.try_run().unwrap();
      assert!(!lio.is_full(), "every slot is free again");
      for op in &self.ops {
        for id in &op.in_flight_at_drop {
          assert!(
            self.backend.cancelled().contains(id),
            "op {id} was dropped in flight, but never cancelled"
          );
        }
      }
    }
    assert!(self.backend.in_flight().is_empty(), "stopped or completed");

    for (index, op) in self.ops.iter().enumerate() {
      if let Some(before) = op.pushed_at_drop {
        let after = self.pushed(index);
        assert_eq!(
          after, before,
          "op {index} was submitted again after its consumer was dropped"
        );
      }
    }

    let drops = self.drops.lock().unwrap();
    for (index, (op, kind)) in self.ops.iter().zip(&self.kinds).enumerate() {
      if op.submitted && *kind != Kind::Sleep {
        let times = drops.iter().filter(|&&tag| tag as usize == index).count();
        assert_eq!(times, 1, "op {index}'s model was dropped {times} times");
      }
      let delivered = op.delivered.borrow();
      if driver_dropped || op.dropped || !op.submitted {
        continue;
      }
      match kind {
        Kind::Callback | Kind::Future => {
          assert_eq!(delivered.len(), 1, "op {index} delivered once");
        }
        Kind::Stream => assert_eq!(
          delivered.len(),
          op.results.len(),
          "stream {index} delivered every item"
        ),
        Kind::Sleep => {
          assert_eq!(*delivered, [Delivered::Slept], "sleep {index} woke")
        }
      }
    }
  }
}

/// Replays `events` on a fresh driver, then either explores every next
/// event or, at the depth limit, finishes and checks the run.
fn explore(
  kinds: &[Kind],
  cap: usize,
  events: &mut Vec<Event>,
  depth: usize,
  runs: &mut usize,
) {
  let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
    let mut harness = Harness::new(kinds, cap);
    for &event in events.iter() {
      harness.apply(event);
    }
    let next = harness.events(events.last().copied());
    if events.len() == depth || next.is_empty() {
      harness.finish();
      None
    } else {
      Some(next)
    }
  }));
  match outcome {
    Err(panic) => {
      eprintln!("failing ordering: kinds={kinds:?} cap={cap} {events:?}");
      std::panic::resume_unwind(panic);
    }
    Ok(None) => *runs += 1,
    Ok(Some(next)) => {
      for event in next {
        events.push(event);
        explore(kinds, cap, events, depth, runs);
        events.pop();
      }
    }
  }
}

fn depth() -> Option<usize> {
  match std::env::var("LIO_LIFECYCLE_DEPTH") {
    Ok(depth) => Some(depth.parse().expect("LIO_LIFECYCLE_DEPTH is a number")),
    Err(_) if cfg!(miri) => None,
    Err(_) => Some(6),
  }
}

/// Every ordering for one pairing of consumer kinds, at both capacities.
fn every_ordering(first: Kind, second: Kind) {
  let Some(depth) = depth() else {
    eprintln!("skipped under Miri: set LIO_LIFECYCLE_DEPTH to run it");
    return;
  };
  let mut runs = 0;
  for cap in [1, 2] {
    explore(&[first, second], cap, &mut Vec::new(), depth, &mut runs);
  }
  eprintln!("checked {runs} orderings at depth {depth}");
}

/// One test per pairing, so the runner spreads them across cores: under
/// Miri the whole enumeration on one thread takes many minutes.
macro_rules! every_ordering_of {
  ($($name:ident: $first:ident, $second:ident;)*) => {
    mod every_ordering_of {
      use super::*;
      $(
        #[test]
        fn $name() {
          every_ordering(Kind::$first, Kind::$second);
        }
      )*
    }
  };
}

every_ordering_of! {
  callback_then_callback: Callback, Callback;
  callback_then_future: Callback, Future;
  callback_then_stream: Callback, Stream;
  callback_then_sleep: Callback, Sleep;
  future_then_callback: Future, Callback;
  future_then_future: Future, Future;
  future_then_stream: Future, Stream;
  future_then_sleep: Future, Sleep;
  stream_then_callback: Stream, Callback;
  stream_then_future: Stream, Future;
  stream_then_stream: Stream, Stream;
  stream_then_sleep: Stream, Sleep;
  sleep_then_callback: Sleep, Callback;
  sleep_then_future: Sleep, Future;
  sleep_then_stream: Sleep, Stream;
  sleep_then_sleep: Sleep, Sleep;
}
