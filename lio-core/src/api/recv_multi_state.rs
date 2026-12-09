#[cfg(verus_keep_ghost)]
use vstd::prelude::*;

#[cfg_attr(verus_keep_ghost, verus_verify)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecvDoneOutcome {
  EofEnd,
  YieldAndRearm,
  CancelledEnd,
  YieldErrAndEnd,
}

#[cfg_attr(
  verus_keep_ghost,
  verus_spec(res =>
    ensures
      is_ok && is_eof ==> res == RecvDoneOutcome::EofEnd,
      is_ok && !is_eof ==> res == RecvDoneOutcome::YieldAndRearm,
      !is_ok && is_cancelled_err ==> res == RecvDoneOutcome::CancelledEnd,
      !is_ok && !is_cancelled_err ==> res == RecvDoneOutcome::YieldErrAndEnd,
  )
)]
pub const fn resolve_recv_done(
  is_ok: bool,
  is_eof: bool,
  is_cancelled_err: bool,
) -> RecvDoneOutcome {
  if is_ok {
    if is_eof {
      RecvDoneOutcome::EofEnd
    } else {
      RecvDoneOutcome::YieldAndRearm
    }
  } else if is_cancelled_err {
    RecvDoneOutcome::CancelledEnd
  } else {
    RecvDoneOutcome::YieldErrAndEnd
  }
}
