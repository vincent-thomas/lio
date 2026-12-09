#[cfg(verus_keep_ghost)]
use vstd::prelude::*;

#[cfg_attr(verus_keep_ghost, verus_verify)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MultiDoneOutcome {
  YieldOkAndEnd,
  YieldOkAndRearm,
  EndStream,
  RearmSilently,
  YieldErrAndEnd,
}

#[cfg_attr(
  verus_keep_ghost,
  verus_spec(res =>
    ensures
      is_ok && stream_cancelled ==> res == MultiDoneOutcome::YieldOkAndEnd,
      is_ok && !stream_cancelled ==> res == MultiDoneOutcome::YieldOkAndRearm,
      !is_ok && is_cancelled_err && stream_cancelled ==> res == MultiDoneOutcome::EndStream,
      !is_ok && is_cancelled_err && !stream_cancelled ==> res == MultiDoneOutcome::RearmSilently,
      !is_ok && !is_cancelled_err ==> res == MultiDoneOutcome::YieldErrAndEnd,
  )
)]
pub const fn resolve_multi_done(
  is_ok: bool,
  is_cancelled_err: bool,
  stream_cancelled: bool,
) -> MultiDoneOutcome {
  if is_ok {
    if stream_cancelled {
      MultiDoneOutcome::YieldOkAndEnd
    } else {
      MultiDoneOutcome::YieldOkAndRearm
    }
  } else if is_cancelled_err {
    if stream_cancelled {
      MultiDoneOutcome::EndStream
    } else {
      MultiDoneOutcome::RearmSilently
    }
  } else {
    MultiDoneOutcome::YieldErrAndEnd
  }
}
