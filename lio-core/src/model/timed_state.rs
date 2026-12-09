#[cfg(verus_keep_ghost)]
use vstd::prelude::*;

#[cfg_attr(verus_keep_ghost, verus_verify)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TimedPhase {
  Init { cancel_requested: bool },
  Linked { timeout_fired: bool, explicit_cancel: bool },
  Wheel { expired: bool, explicit_cancel: bool },
  Done,
}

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
      match phase {
        TimedPhase::Init { .. } => res == TimedPhase::Init { cancel_requested: true },
        TimedPhase::Linked { timeout_fired, .. } => {
          res == TimedPhase::Linked { timeout_fired, explicit_cancel: true }
        }
        TimedPhase::Wheel { expired, .. } => {
          res == TimedPhase::Wheel { expired, explicit_cancel: true }
        }
        TimedPhase::Done => res == TimedPhase::Done,
      }
  )
)]
pub const fn on_explicit_cancel(phase: TimedPhase) -> TimedPhase {
  match phase {
    TimedPhase::Init { .. } => TimedPhase::Init { cancel_requested: true },
    TimedPhase::Linked { timeout_fired, .. } => {
      TimedPhase::Linked { timeout_fired, explicit_cancel: true }
    }
    TimedPhase::Wheel { expired, .. } => {
      TimedPhase::Wheel { expired, explicit_cancel: true }
    }
    TimedPhase::Done => TimedPhase::Done,
  }
}

#[cfg_attr(
  verus_keep_ghost,
  verus_spec(res =>
    ensures
      match phase {
        TimedPhase::Linked { explicit_cancel, .. } => {
          res == TimedPhase::Linked { timeout_fired: true, explicit_cancel }
        }
        TimedPhase::Wheel { explicit_cancel, .. } => {
          res == TimedPhase::Wheel { expired: true, explicit_cancel }
        }
        other => res == other,
      }
  )
)]
pub const fn on_timer_fired(phase: TimedPhase) -> TimedPhase {
  match phase {
    TimedPhase::Linked { explicit_cancel, .. } => {
      TimedPhase::Linked { timeout_fired: true, explicit_cancel }
    }
    TimedPhase::Wheel { explicit_cancel, .. } => {
      TimedPhase::Wheel { expired: true, explicit_cancel }
    }
    other => other,
  }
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
