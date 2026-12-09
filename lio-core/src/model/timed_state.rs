#[cfg(verus_keep_ghost)]
use vstd::prelude::*;

#[cfg_attr(verus_keep_ghost, verus_verify)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TimedResolution {
  PrimaryValue,
  TimedOut,
  Cancelled,
}

#[cfg_attr(
  verus_keep_ghost,
  verus_spec(res =>
    ensures
      !primary_cancelled ==> res == TimedResolution::PrimaryValue,
      primary_cancelled && explicit_cancel ==> res == TimedResolution::Cancelled,
      primary_cancelled && !explicit_cancel && timer_expired ==> res == TimedResolution::TimedOut,
      primary_cancelled && !explicit_cancel && !timer_expired ==> res == TimedResolution::Cancelled,
  )
)]
pub const fn resolve_cancelled_primary(
  primary_cancelled: bool,
  explicit_cancel: bool,
  timer_expired: bool,
) -> TimedResolution {
  if !primary_cancelled {
    TimedResolution::PrimaryValue
  } else if explicit_cancel {
    TimedResolution::Cancelled
  } else if timer_expired {
    TimedResolution::TimedOut
  } else {
    TimedResolution::Cancelled
  }
}

#[cfg(verus_keep_ghost)]
verus! {
fn verify_explicit_cancel_beats_timer_expiry(timer_expired: bool) {
  let res = resolve_cancelled_primary(true, true, timer_expired);
  assert(res == TimedResolution::Cancelled);
}
}
