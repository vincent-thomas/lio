use std::cell::RefCell;
use std::future::Future;
use std::rc::Rc;
use std::task::{Context, Poll, Waker};

use lio::api;
use lio::api::ops::Read;
use lio::backend::testing::{POISON, ScriptedBackend};
use lio::backend::{Checked, OpId, OpMask};
use lio::model::{Cx, Next, OpModel, OpStream, Step};
use lio::sync::{join, select};
use lio::{
  BufResult, Error, ErrorKind, Handle, Io, IoStream, Lio, LioConfig, Task,
  ready, ready_in_stream,
};

type ReadOp = Io<Read<Vec<u8>>>;

fn scripted(cap: usize) -> (ScriptedBackend, Lio) {
  let backend = ScriptedBackend::new_in(lio::alloc::global());
  let lio = Lio::new_with_config(
    Checked::new(backend.clone()),
    LioConfig::with_capacity(cap).growable_tasks(true),
    lio::alloc::global(),
  )
  .unwrap();
  (backend, lio)
}

fn collect<M>(lio: &Lio, model: M) -> (Rc<RefCell<Vec<M::Item>>>, Task)
where
  M: OpModel + 'static,
{
  let items = Rc::new(RefCell::new(Vec::new()));
  let sink = Rc::clone(&items);
  let task = Io::new(model)
    .with_lio(lio)
    .when_done(move |item| sink.borrow_mut().push(item));
  (items, task)
}

fn finish_only(backend: &ScriptedBackend, lio: &Lio, result: usize) {
  lio.try_run().unwrap();
  let in_flight = backend.in_flight();
  assert_eq!(in_flight.len(), 1, "expected one operation in flight");
  backend.complete_ok(in_flight[0], result);
  lio.try_run().unwrap();
}

fn only_mask(backend: &ScriptedBackend, lio: &Lio) -> OpMask {
  lio.try_run().unwrap();
  let in_flight = backend.in_flight();
  assert_eq!(in_flight.len(), 1, "expected one operation in flight");
  backend.op_meta(in_flight[0]).unwrap().mask
}

#[test]
fn read_gives_back_the_buffer_with_what_was_written() {
  let (backend, lio) = scripted(4);
  let stdin = Handle::stdin();
  let (items, _task) =
    collect(&lio, api::read(&stdin, Vec::<u8>::with_capacity(8)));

  assert!(items.borrow().is_empty());
  finish_only(&backend, &lio, 3);

  let mut items = items.borrow_mut();
  let (result, buf) = items.pop().unwrap();
  assert_eq!(result.unwrap(), 3);
  assert_eq!(buf, vec![POISON; 3]);
  assert!(items.is_empty());
}

fn in_flight(backend: &ScriptedBackend, mask: OpMask) -> Vec<OpId> {
  let mut ids = backend.in_flight().to_vec();
  ids.retain(|&id| backend.op_meta(id).is_some_and(|m| m.mask == mask));
  ids
}

fn reads(backend: &ScriptedBackend) -> Vec<OpId> {
  in_flight(backend, OpMask::READ)
}

fn writes(backend: &ScriptedBackend) -> Vec<OpId> {
  in_flight(backend, OpMask::WRITE)
}

fn finish_ok(backend: &ScriptedBackend, lio: &Lio, id: OpId, val: usize) {
  backend.complete_ok(id, val);
  lio.try_run().unwrap();
  lio.try_run().unwrap();
}

fn finish_errno(backend: &ScriptedBackend, lio: &Lio, id: OpId, code: i32) {
  backend.complete_err(id, Error::from_os(ErrorKind::Other, code));
  lio.try_run().unwrap();
  lio.try_run().unwrap();
}

#[test]
fn copy_reads_the_next_chunk_while_it_writes_the_last() {
  let (backend, lio) = scripted(4);
  let (stdin, stdout) = (Handle::stdin(), Handle::stdout());
  let (items, _task) = collect(&lio, lio::io::copy(&stdin, &stdout));
  lio.try_run().unwrap();
  assert_eq!((reads(&backend).len(), writes(&backend).len()), (1, 0));

  finish_ok(&backend, &lio, reads(&backend)[0], 5);
  assert_eq!((reads(&backend).len(), writes(&backend).len()), (1, 1));

  finish_ok(&backend, &lio, writes(&backend)[0], 2);
  assert_eq!((reads(&backend).len(), writes(&backend).len()), (1, 1));

  finish_ok(&backend, &lio, reads(&backend)[0], 4);
  assert_eq!((reads(&backend).len(), writes(&backend).len()), (0, 1));

  finish_ok(&backend, &lio, writes(&backend)[0], 3);
  assert_eq!((reads(&backend).len(), writes(&backend).len()), (1, 1));

  finish_ok(&backend, &lio, reads(&backend)[0], 0);
  assert_eq!((reads(&backend).len(), writes(&backend).len()), (0, 1));
  assert!(items.borrow().is_empty(), "the last chunk is not written yet");

  finish_ok(&backend, &lio, writes(&backend)[0], 4);
  assert_eq!(items.borrow_mut().pop().unwrap().unwrap(), 9);
  assert_eq!(backend.in_flight(), [] as [lio::backend::OpId; 0]);
  assert_eq!(backend.pushed().len(), 6, "three reads and three writes");
}

#[test]
fn copy_n_reads_no_further_than_its_limit() {
  let (backend, lio) = scripted(4);
  let (stdin, stdout) = (Handle::stdin(), Handle::stdout());
  let (items, _task) = collect(&lio, lio::io::copy_n(&stdin, &stdout, 6));
  lio.try_run().unwrap();

  finish_ok(&backend, &lio, reads(&backend)[0], 4);
  let ahead = reads(&backend);
  assert_eq!((ahead.len(), writes(&backend).len()), (1, 1));
  finish_ok(&backend, &lio, ahead[0], 2);
  finish_ok(&backend, &lio, writes(&backend)[0], 4);
  assert_eq!((reads(&backend).len(), writes(&backend).len()), (0, 1));
  finish_ok(&backend, &lio, writes(&backend)[0], 2);

  assert_eq!(items.borrow_mut().pop().unwrap().unwrap(), 6);
  assert_eq!(backend.pushed().len(), 4, "two reads and two writes");

  let (items, _task) = collect(&lio, lio::io::copy_n(&stdin, &stdout, 0));
  lio.try_run().unwrap();
  assert_eq!(items.borrow_mut().pop().unwrap().unwrap(), 0);
  assert_eq!(backend.pushed().len(), 4, "a limit of zero submits nothing");
}

#[test]
fn copy_stops_at_the_first_error() {
  let (backend, lio) = scripted(4);
  let (stdin, stdout) = (Handle::stdin(), Handle::stdout());
  let (items, _task) = collect(&lio, lio::io::copy(&stdin, &stdout));

  finish_only(&backend, &lio, 4);
  lio.try_run().unwrap();
  let ahead = reads(&backend);
  finish_errno(&backend, &lio, writes(&backend)[0], 9);

  let err = items.borrow_mut().pop().unwrap().unwrap_err();
  assert_eq!(err.raw_os_error(), Some(9));
  assert_eq!(backend.cancelled(), ahead, "the read beside it is cancelled");
  backend.complete_all(Err(Error::new(ErrorKind::Cancelled)));
  lio.try_run().unwrap();
  assert_eq!(backend.in_flight(), [] as [lio::backend::OpId; 0]);

  let (items, _task) = collect(&lio, lio::io::copy(&stdin, &stdout));
  finish_only(&backend, &lio, 4);
  lio.try_run().unwrap();
  let writing = writes(&backend);
  finish_errno(&backend, &lio, reads(&backend)[0], 5);
  let err = items.borrow_mut().pop().unwrap().unwrap_err();
  assert_eq!(err.raw_os_error(), Some(5));
  assert!(backend.cancelled().ends_with(&writing));
  backend.complete_all(Err(Error::new(ErrorKind::Cancelled)));
  lio.try_run().unwrap();
}

#[test]
fn join_has_both_operations_in_flight_and_waits_for_both() {
  let (backend, lio) = scripted(4);
  let stdin = Handle::stdin();
  let join = join((
    api::read(&stdin, Vec::<u8>::with_capacity(8)),
    api::read(&stdin, Vec::<u8>::with_capacity(8)),
  ));
  let (items, _task) = collect(&lio, join);
  lio.try_run().unwrap();

  let in_flight = backend.in_flight();
  assert_eq!(in_flight.len(), 2);

  backend.complete_ok(in_flight[1], 1);
  lio.try_run().unwrap();
  assert!(items.borrow().is_empty());
  backend.complete_ok(in_flight[0], 2);
  lio.try_run().unwrap();

  let ((first, first_buf), (second, second_buf)) =
    items.borrow_mut().pop().unwrap();
  assert_eq!((first.unwrap(), first_buf.len()), (2, 2));
  assert_eq!((second.unwrap(), second_buf.len()), (1, 1));
}

#[test]
fn composites_nest() {
  let (backend, lio) = scripted(4);
  let (stdin, stdout) = (Handle::stdin(), Handle::stdout());
  let model =
    join((lio::io::copy(&stdin, &stdout), api::write(&stdout, b"hi".to_vec())));
  let (items, _task) = collect(&lio, model);
  lio.try_run().unwrap();
  assert_eq!(backend.in_flight().len(), 2);

  backend.complete_all(Ok(0));
  lio.try_run().unwrap();

  let (copied, (written, buf)) = items.borrow_mut().pop().unwrap();
  assert_eq!(copied.unwrap(), 0);
  assert_eq!(written.unwrap(), 0);
  assert_eq!(buf, b"hi");
}

#[test]
fn cancelling_a_task_cancels_what_it_has_in_flight() {
  let (backend, lio) = scripted(4);
  let stdin = Handle::stdin();
  let join = join((
    api::read(&stdin, Vec::<u8>::with_capacity(8)),
    api::read(&stdin, Vec::<u8>::with_capacity(8)),
  ));
  let (items, task) = collect(&lio, join);
  lio.try_run().unwrap();
  let in_flight = backend.in_flight();

  task.cancel();
  assert_eq!(backend.cancelled(), in_flight);

  backend.complete_all(Err(Error::new(ErrorKind::Cancelled)));
  lio.try_run().unwrap();
  assert!(items.borrow().is_empty());
  assert_eq!(backend.in_flight(), [] as [lio::backend::OpId; 0]);
}

#[test]
fn a_dropped_future_cancels_its_model() {
  let (backend, lio) = scripted(4);
  let stdin = Handle::stdin();
  let read = api::read(&stdin, Vec::<u8>::with_capacity(8)).with_lio(&lio);
  let mut future = Box::pin(IntoFuture::into_future(read));
  let mut cx = Context::from_waker(Waker::noop());
  assert!(future.as_mut().poll(&mut cx).is_pending());
  lio.try_run().unwrap();
  let in_flight = backend.in_flight();

  drop(future);
  assert_eq!(backend.cancelled(), in_flight);
  backend.complete_all(Err(Error::new(ErrorKind::Cancelled)));
  lio.try_run().unwrap();
}

#[test]
fn a_future_resolves_to_the_item() {
  let (backend, lio) = scripted(4);
  let stdin = Handle::stdin();
  let read = api::read(&stdin, Vec::<u8>::with_capacity(8)).with_lio(&lio);
  let mut future = Box::pin(IntoFuture::into_future(read));
  let mut cx = Context::from_waker(Waker::noop());
  assert!(future.as_mut().poll(&mut cx).is_pending());

  finish_only(&backend, &lio, 4);

  let Poll::Ready((result, buf)) = future.as_mut().poll(&mut cx) else {
    panic!("the read finished");
  };
  assert_eq!((result.unwrap(), buf.len()), (4, 4));
}

struct Chunks {
  from: Handle,
  read: ReadOp,
  ended: bool,
}

impl OpStream for Chunks {
  type Item = BufResult<usize, Vec<u8>>;

  fn poll_next<'a>(&mut self, mut cx: Cx<'a>) -> Next<'a, Self::Item> {
    if self.ended {
      return Next::End(cx);
    }
    let (result, buf) = ready_in_stream!(cx, self.read);
    match result {
      Ok(n) if n > 0 => {
        self.read = api::read(&self.from, Vec::<u8>::with_capacity(4));
      }
      _ => self.ended = true,
    }
    Next::Item((result, buf), cx)
  }
}

#[test]
fn a_stream_yields_until_it_is_done() {
  let (backend, lio) = scripted(4);
  let from = Handle::stdin();
  let read = api::read(&from, Vec::<u8>::with_capacity(4));
  let items = Rc::new(RefCell::new(Vec::new()));
  let sink = Rc::clone(&items);
  let _task = IoStream::new(Chunks { from, read, ended: false })
    .with_lio(&lio)
    .for_each(move |item| sink.borrow_mut().push(item));

  finish_only(&backend, &lio, 4);
  finish_only(&backend, &lio, 2);
  finish_only(&backend, &lio, 0);

  let lens: Vec<usize> =
    items.borrow().iter().map(|(_, buf)| buf.len()).collect();
  assert_eq!(lens, [4, 2, 0]);
  assert_eq!(backend.in_flight(), [] as [lio::backend::OpId; 0]);
}

#[test]
fn a_step_waiting_for_a_slot_is_never_submitted_once_its_model_is_dropped() {
  let (backend, lio) = scripted(1);
  let stdin = Handle::stdin();
  let join = join((
    api::read(&stdin, Vec::<u8>::with_capacity(8)),
    api::read(&stdin, Vec::<u8>::with_capacity(8)),
  ));
  let (items, task) = collect(&lio, join);
  lio.try_run().unwrap();
  let first = backend.in_flight();
  assert_eq!(first.len(), 1);

  task.cancel();
  assert_eq!(backend.cancelled(), first);
  backend.complete_all(Err(Error::new(ErrorKind::Cancelled)));
  lio.try_run().unwrap();
  lio.try_run().unwrap();

  assert_eq!(backend.pushed(), first, "the queued read never ran");
  assert!(items.borrow().is_empty());
}

#[test]
fn a_step_that_left_the_queue_is_cancelled_when_its_model_is_dropped() {
  let (backend, lio) = scripted(1);
  let stdin = Handle::stdin();
  api::nop().with_lio(&lio).when_done(|_| {});
  lio.try_run().unwrap();
  let blocker = backend.in_flight();
  let (items, task) =
    collect(&lio, api::read(&stdin, Vec::<u8>::with_capacity(8)));
  assert_eq!(backend.pushed(), blocker, "the read is waiting for a slot");

  backend.complete_all(Ok(0));
  lio.try_run().unwrap();
  lio.try_run().unwrap();
  let read = backend.in_flight();
  assert_eq!(read.len(), 1, "the read took the freed slot");

  task.cancel();
  assert_eq!(backend.cancelled(), read);
  backend.complete_all(Err(Error::new(ErrorKind::Cancelled)));
  lio.try_run().unwrap();
  assert!(items.borrow().is_empty());
}

#[test]
fn a_model_s_next_step_reuses_the_slot_its_last_one_freed() {
  let (backend, lio) = scripted(1);
  let stdin = Handle::stdin();
  let stdout = Handle::stdout();
  let (items, _task) = collect(&lio, lio::io::copy(&stdin, &stdout));
  finish_only(&backend, &lio, 3);
  assert_eq!(only_mask(&backend, &lio), OpMask::WRITE);
  finish_only(&backend, &lio, 3);
  assert_eq!(only_mask(&backend, &lio), OpMask::READ);
  finish_only(&backend, &lio, 0);
  assert_eq!(items.borrow_mut().pop().unwrap().unwrap(), 3);
}

struct Leaks {
  nop: Option<Io<api::ops::Nop>>,
  read: Option<ReadOp>,
  out: Rc<RefCell<Option<ReadOp>>>,
}

impl OpModel for Leaks {
  type Item = ();

  fn poll<'a>(&mut self, mut cx: Cx<'a>) -> Step<'a, ()> {
    let _ = ready!(cx, select((&mut self.nop, &mut self.read)));
    *self.out.borrow_mut() = self.read.take();
    Step::Done((), cx)
  }
}

#[test]
fn an_operation_in_flight_can_move_to_another_model() {
  let (backend, lio) = scripted(4);
  let out = Rc::new(RefCell::new(None));
  let read = api::read(&Handle::stdin(), Vec::with_capacity(8));
  let _task = Io::new(Leaks {
    nop: Some(api::nop()),
    read: Some(read),
    out: Rc::clone(&out),
  })
  .with_lio(&lio)
  .when_done(|()| {});
  lio.try_run().unwrap();
  let nop_id = in_flight(&backend, OpMask::NOP)[0];
  finish_ok(&backend, &lio, nop_id, 0);

  let in_flight_read = out.borrow_mut().take().unwrap();
  assert_eq!(reads(&backend).len(), 1);

  let (items, _task) = collect(&lio, in_flight_read);
  assert_eq!(backend.pushed().len(), 2, "read is not submitted again");
  finish_only(&backend, &lio, 3);
  let (result, buf) = items.borrow_mut().pop().unwrap();
  assert_eq!((result.unwrap(), buf.len()), (3, 3));
}

struct HandsOut {
  nop: Option<Io<api::ops::Nop>>,
  first: Option<ReadOp>,
  second: Option<ReadOp>,
  out: Rc<RefCell<Option<ReadOp>>>,
}

impl OpModel for HandsOut {
  type Item = ();

  fn poll<'a>(&mut self, mut cx: Cx<'a>) -> Step<'a, ()> {
    let _ =
      ready!(cx, select((&mut self.nop, &mut self.first, &mut self.second)));
    drop(self.first.take());
    *self.out.borrow_mut() = self.second.take();
    Step::Done((), cx)
  }
}

#[test]
fn an_operation_waiting_for_a_slot_can_move_to_another_model() {
  let (backend, lio) = scripted(2);
  let out = Rc::new(RefCell::new(None));
  let read = || api::read(&Handle::stdin(), Vec::with_capacity(8));
  let _task = Io::new(HandsOut {
    nop: Some(api::nop()),
    first: Some(read()),
    second: Some(read()),
    out: Rc::clone(&out),
  })
  .with_lio(&lio)
  .when_done(|()| {});
  lio.try_run().unwrap();
  let nop_id = in_flight(&backend, OpMask::NOP)[0];
  let given_up = reads(&backend)[0];
  assert_eq!(backend.pushed().len(), 2, "second read waits for a slot");

  finish_ok(&backend, &lio, nop_id, 0);
  assert_eq!(backend.cancelled(), [given_up]);

  let _blocker = api::nop().with_lio(&lio).when_done(|_| {});
  let blocker_id = in_flight(&backend, OpMask::NOP)[0];
  let waiting_read = out.borrow_mut().take().unwrap();
  let (items, _task) = collect(&lio, waiting_read);
  assert_eq!(backend.pushed().len(), 3, "waiting read still lacks a slot");

  backend.complete_err(given_up, Error::new(ErrorKind::Cancelled));
  lio.try_run().unwrap();
  assert_eq!(reads(&backend).len(), 1, "waiting read got the freed slot");

  finish_ok(&backend, &lio, reads(&backend)[0], 3);
  finish_ok(&backend, &lio, blocker_id, 0);
  let (result, buf) = items.borrow_mut().pop().unwrap();
  assert_eq!((result.unwrap(), buf.len()), (3, 3));
  assert!(!lio.is_full());
}

struct TwoNops {
  left: u8,
  nop: Io<api::ops::Nop>,
}

impl TwoNops {
  fn new() -> Self {
    Self { left: 2, nop: api::nop() }
  }
}

impl OpModel for TwoNops {
  type Item = lio::Result<u8>;

  fn poll<'a>(&mut self, mut cx: Cx<'a>) -> Step<'a, Self::Item> {
    loop {
      if let Err(err) = ready!(cx, self.nop) {
        return Step::Done(Err(err), cx);
      }
      self.left -= 1;
      if self.left == 0 {
        return Step::Done(Ok(2), cx);
      }
      self.nop = api::nop();
    }
  }
}

#[test]
fn io_runs_a_model_of_your_own_like_one_of_lio_s() {
  let (backend, lio) = scripted(1);

  let done = Rc::new(RefCell::new(None));
  let sink = Rc::clone(&done);
  Io::new(TwoNops::new())
    .with_lio(&lio)
    .when_done(move |item| *sink.borrow_mut() = Some(item));
  finish_only(&backend, &lio, 0);
  finish_only(&backend, &lio, 0);
  assert_eq!(done.borrow_mut().take().unwrap().unwrap(), 2);

  let mut future =
    Box::pin(IntoFuture::into_future(Io::new(TwoNops::new()).with_lio(&lio)));
  let mut cx = Context::from_waker(Waker::noop());
  assert!(future.as_mut().poll(&mut cx).is_pending());
  finish_only(&backend, &lio, 0);
  assert!(future.as_mut().poll(&mut cx).is_pending());
  finish_only(&backend, &lio, 0);
  let Poll::Ready(item) = future.as_mut().poll(&mut cx) else {
    panic!("the model is done");
  };
  assert_eq!(item.unwrap(), 2);

  assert_eq!(backend.pushed().len(), 4);
}

#[test]
fn a_model_doing_two_things_at_once_still_fits_one_slot() {
  let (backend, lio) = scripted(1);
  let stdin = Handle::stdin();
  let join = join((
    api::read(&stdin, Vec::<u8>::with_capacity(8)),
    api::read(&stdin, Vec::<u8>::with_capacity(8)),
  ));
  let (items, _task) = collect(&lio, join);

  finish_only(&backend, &lio, 3);
  assert!(items.borrow().is_empty());
  finish_only(&backend, &lio, 2);

  let ((first, _), (second, _)) = items.borrow_mut().pop().unwrap();
  assert_eq!((first.unwrap(), second.unwrap()), (3, 2));
  assert_eq!(backend.pushed().len(), 2);
}

#[test]
fn a_model_takes_one_slot_however_many_steps_it_has() {
  let (backend, lio) = scripted(2);
  let (items, _task) = collect(&lio, TwoNops::new());
  assert!(!lio.is_full());
  finish_only(&backend, &lio, 0);
  assert!(!lio.is_full());
  finish_only(&backend, &lio, 0);
  assert_eq!(items.borrow_mut().pop().unwrap().unwrap(), 2);
  let ids = backend.pushed();
  assert_eq!(ids[0], ids[1], "both steps ran in the model's slot");
}

#[test]
fn run_stream_gives_a_stream_s_items_one_at_a_time() {
  let (backend, lio) = scripted(4);
  let from = Handle::stdin();
  let read = api::read(&from, Vec::<u8>::with_capacity(4));
  let mut stream =
    IoStream::new(Chunks { from, read, ended: false }).with_lio(&lio).start();
  let mut cx = Context::from_waker(Waker::noop());

  let mut lens = Vec::new();
  for result in [4, 2, 0] {
    assert!(Box::pin(stream.next()).as_mut().poll(&mut cx).is_pending());
    finish_only(&backend, &lio, result);
    let Poll::Ready(Some((_, buf))) =
      Box::pin(stream.next()).as_mut().poll(&mut cx)
    else {
      panic!("the chunk that was read is an item");
    };
    lens.push(buf.len());
  }
  assert_eq!(lens, [4, 2, 0]);
  let end = Box::pin(stream.next()).as_mut().poll(&mut cx);
  assert!(matches!(end, Poll::Ready(None)));
}
