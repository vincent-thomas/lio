use core::time::Duration;
use std::alloc::System;

use lio_core::alloc::{AllocHandle, StaticAlloc};
use lio_core::backend::testing::ScriptedBackend;
use lio_core::backend::{
  Caps, Checked, Completions, Cqe, IoBackend, OpId, RawCloseFn, RawHandle,
  Submission, SysOp,
};
use lio_core::time::Instant;

static ALLOC: StaticAlloc<System> = StaticAlloc::new(System);

const unsafe fn noop_close(_raw: RawHandle) {}

struct RogueWaitBackend;

impl IoBackend for RogueWaitBackend {
  fn init(&mut self, _cap: usize, _alloc: AllocHandle) -> lio_core::Result<()> {
    Ok(())
  }

  fn now(&self) -> Instant {
    Instant::from_nanos(0)
  }

  fn raw_close(&self) -> RawCloseFn {
    // SAFETY: synthetic close hook for test backend.
    unsafe { RawCloseFn::new(noop_close) }
  }

  fn capabilities(&self) -> Caps {
    Caps::default()
  }

  fn submit(
    &mut self,
    _batch: &[Submission<'_>],
    _done: &mut Completions<'_>,
  ) -> lio_core::Result<()> {
    Ok(())
  }

  fn wait(
    &mut self,
    _timeout: Option<Duration>,
    done: &mut Completions<'_>,
  ) -> lio_core::Result<()> {
    done.push(Cqe::ok(OpId(1), 0));
    Ok(())
  }

  fn cancel(&mut self, _id: OpId, _done: &mut Completions<'_>) {}
}

#[test]
#[cfg_attr(not(panic = "unwind"), ignore = "catches a panic")]
fn checked_panic_in_submit_wait_or_cancel_with_in_flight_op_poisons_drop() {
  let alloc = ALLOC.handle();

  let mut b1 = Checked::new(ScriptedBackend::new_in(alloc.clone()));
  b1.init(1, alloc.clone()).unwrap();
  let mut buf1 = Vec::with_capacity_in(4, alloc.clone());
  let mut done1 = Completions::new(&mut buf1);
  b1.submit(&[Submission::new(OpId(0), SysOp::Nop)], &mut done1).unwrap();
  assert!(
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
      let mut s = Vec::with_capacity_in(4, alloc.clone());
      let mut d = Completions::new(&mut s);
      let _ = b1.submit(&[Submission::new(OpId(1), SysOp::Nop)], &mut d);
    }))
    .is_err()
  );
  drop(b1);

  let mut b2 = Checked::new(RogueWaitBackend);
  b2.init(1, alloc.clone()).unwrap();
  let mut buf2 = Vec::with_capacity_in(4, alloc.clone());
  let mut done2 = Completions::new(&mut buf2);
  b2.submit(&[Submission::new(OpId(0), SysOp::Nop)], &mut done2).unwrap();
  assert!(
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
      let mut s = Vec::with_capacity_in(4, alloc.clone());
      let mut d = Completions::new(&mut s);
      let _ = b2.wait(Some(Duration::ZERO), &mut d);
    }))
    .is_err()
  );
  drop(b2);

  let mut b3 = Checked::new(ScriptedBackend::new_in(alloc.clone()));
  b3.init(1, alloc.clone()).unwrap();
  let mut buf3 = Vec::with_capacity_in(4, alloc.clone());
  let mut done3 = Completions::new(&mut buf3);
  b3.submit(&[Submission::new(OpId(0), SysOp::Nop)], &mut done3).unwrap();
  assert!(
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
      let mut s = Vec::with_capacity_in(4, alloc.clone());
      let mut d = Completions::new(&mut s);
      b3.cancel(OpId(1), &mut d);
    }))
    .is_err()
  );
  drop(b3);

  let mut b4 = Checked::new(ScriptedBackend::new_in(alloc.clone()));
  b4.init(1, alloc.clone()).unwrap();
  let mut buf4 = Vec::with_capacity_in(4, alloc);
  let mut done4 = Completions::new(&mut buf4);
  b4.submit(&[Submission::new(OpId(0), SysOp::Nop)], &mut done4).unwrap();
  b4.poison();
  drop(b4);
}
