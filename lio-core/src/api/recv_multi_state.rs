#[cfg(verus_keep_ghost)]
use vstd::prelude::*;

#[cfg_attr(verus_keep_ghost, verus_verify)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecvDoneOutcome {
  EofEnd,
  YieldAndRearm,
  Rearm,
  CancelledEnd,
  YieldErrAndEnd,
}

#[allow(clippy::fn_params_excessive_bools)]
#[cfg_attr(
  verus_keep_ghost,
  verus_spec(res =>
    ensures
      is_ok && is_eof ==> res == RecvDoneOutcome::EofEnd,
      is_ok && !is_eof ==> res == RecvDoneOutcome::YieldAndRearm,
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
