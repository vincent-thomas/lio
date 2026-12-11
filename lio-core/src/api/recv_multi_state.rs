#[cfg(verus_keep_ghost)]
use vstd::prelude::*;

#[cfg_attr(verus_keep_ghost, verus_verify)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecvDoneOutcome {
  EofEnd,
  YieldAndEnd,
  YieldAndRearm,
  Rearm,
  CancelledEnd,
  YieldErrAndEnd,
}

#[cfg(verus_keep_ghost)]
verus! {
impl RecvDoneOutcome {
  pub open spec fn rearms_spec(self) -> bool {
    matches!(self, RecvDoneOutcome::YieldAndRearm | RecvDoneOutcome::Rearm)
  }
}
}

#[allow(clippy::fn_params_excessive_bools)]
#[cfg_attr(
  verus_keep_ghost,
  verus_spec(res =>
    ensures
      cancelled ==> !res.rearms_spec(),
      is_ok && is_eof ==> res == RecvDoneOutcome::EofEnd,
      is_ok && !is_eof && cancelled ==> res == RecvDoneOutcome::YieldAndEnd,
      is_ok && !is_eof && !cancelled ==> res == RecvDoneOutcome::YieldAndRearm,
      !is_ok && is_cancelled_err && cancelled ==> res == RecvDoneOutcome::CancelledEnd,
      !is_ok && is_cancelled_err && !cancelled ==> res == RecvDoneOutcome::Rearm,
      !is_ok && !is_cancelled_err ==> res == RecvDoneOutcome::YieldErrAndEnd,
  )
)]
pub const fn resolve_recv_done(
  is_ok: bool,
  is_eof: bool,
  is_cancelled_err: bool,
  cancelled: bool,
) -> RecvDoneOutcome {
  if is_ok {
    if is_eof {
      RecvDoneOutcome::EofEnd
    } else if cancelled {
      RecvDoneOutcome::YieldAndEnd
    } else {
      RecvDoneOutcome::YieldAndRearm
    }
  } else if is_cancelled_err {
    if cancelled {
      RecvDoneOutcome::CancelledEnd
    } else {
      RecvDoneOutcome::Rearm
    }
  } else {
    RecvDoneOutcome::YieldErrAndEnd
  }
}

#[cfg(verus_keep_ghost)]
verus! {
fn verify_multi_cancel_monotonicity_and_spurious_cancel(
  is_ok: bool,
  is_eof: bool,
  is_cancelled_err: bool,
) {
  let after_cancel = resolve_recv_done(is_ok, is_eof, is_cancelled_err, true);
  assert(!after_cancel.rearms_spec());

  let spurious = resolve_recv_done(false, false, true, false);
  assert(spurious == RecvDoneOutcome::Rearm);

  let explicit = resolve_recv_done(false, false, true, true);
  assert(explicit == RecvDoneOutcome::CancelledEnd);

  let raced_ok = resolve_recv_done(true, false, false, true);
  assert(raced_ok == RecvDoneOutcome::YieldAndEnd);
}
}
