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

#[cfg_attr(verus_keep_ghost, verus_verify)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TimedPhase {
  Init,
  Linked,
  Wheel,
}

#[cfg_attr(verus_keep_ghost, verus_verify)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TimedCancelDecision {
  pub cancel_inner: bool,
  pub cancel_timer: bool,
}

#[cfg_attr(
  verus_keep_ghost,
  verus_spec(res =>
    ensures
      res.cancel_inner,
      res.cancel_timer == !matches!(phase, TimedPhase::Init),
  )
)]
pub const fn decide_timed_cancel(phase: TimedPhase) -> TimedCancelDecision {
  match phase {
    TimedPhase::Init => {
      TimedCancelDecision { cancel_inner: true, cancel_timer: false }
    }
    TimedPhase::Linked | TimedPhase::Wheel => {
      TimedCancelDecision { cancel_inner: true, cancel_timer: true }
    }
  }
}

#[cfg_attr(
  verus_keep_ghost,
  verus_spec(res =>
    ensures
      res == (
        has_linked_sqes
        && (max_chain_len == 0 || max_chain_len >= 2)
        && chain_ops_allow
        && !op_hard_only
        && op_capacity >= 2
      ),
  )
)]
pub const fn can_link_timed(
  has_linked_sqes: bool,
  max_chain_len: u16,
  chain_ops_allow: bool,
  op_hard_only: bool,
  op_capacity: usize,
) -> bool {
  has_linked_sqes
    && (max_chain_len == 0 || max_chain_len >= 2)
    && chain_ops_allow
    && !op_hard_only
    && op_capacity >= 2
}

#[cfg(verus_keep_ghost)]
verus! {
fn verify_explicit_cancel_beats_timer_expiry(timer_expired: bool) {
  let res = resolve_cancelled_primary(true, true, timer_expired);
  assert(res == TimedResolution::Cancelled);
}

fn verify_nested_timed_cancel_always_cancels_inner(phase: TimedPhase) {
  let d = decide_timed_cancel(phase);
  assert(d.cancel_inner);
}

fn verify_can_link_timed_requires_all_caps(
  has_linked_sqes: bool,
  max_chain_len: u16,
  chain_ops_allow: bool,
  op_hard_only: bool,
  op_capacity: usize,
) {
  let ok = can_link_timed(
    has_linked_sqes,
    max_chain_len,
    chain_ops_allow,
    op_hard_only,
    op_capacity,
  );
  if ok {
    assert(has_linked_sqes);
    assert(max_chain_len == 0 || max_chain_len >= 2);
    assert(chain_ops_allow);
    assert(!op_hard_only);
    assert(op_capacity >= 2);
  }
}
}
