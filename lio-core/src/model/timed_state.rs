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

#[cfg_attr(verus_keep_ghost, verus_verify)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SleepTimedDecision {
  pub next_sleep_nanos: u128,
  pub map_ok_to_timed_out: bool,
}

#[cfg_attr(
  verus_keep_ghost,
  verus_spec(res =>
    ensures
      timeout_nanos < sleep_nanos ==> (
        res.map_ok_to_timed_out
          && res.next_sleep_nanos == (if has_ticket { sleep_nanos } else { timeout_nanos })
      ),
      timeout_nanos >= sleep_nanos ==> (
        !res.map_ok_to_timed_out
          && res.next_sleep_nanos == sleep_nanos
      ),
  )
)]
pub const fn decide_sleep_poll_timed(
  sleep_nanos: u128,
  timeout_nanos: u128,
  has_ticket: bool,
) -> SleepTimedDecision {
  if timeout_nanos < sleep_nanos {
    let next_sleep_nanos = if has_ticket { sleep_nanos } else { timeout_nanos };
    SleepTimedDecision { next_sleep_nanos, map_ok_to_timed_out: true }
  } else {
    SleepTimedDecision {
      next_sleep_nanos: sleep_nanos,
      map_ok_to_timed_out: false,
    }
  }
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

fn verify_can_link_timed_agrees_with_chain_caps(
  has_linked_sqes: bool,
  max_chain_len: u16,
  op_bit: u32,
  chain_ops_bits: u32,
  hard_only_bits: u32,
  op_capacity: usize,
)
  requires
    op_bit != 0,
{
  let chain_ops_allow = chain_ops_bits == 0 || (op_bit & !chain_ops_bits) == 0;
  let op_hard_only = (op_bit & hard_only_bits) != 0;
  let timed_ok = can_link_timed(
    has_linked_sqes,
    max_chain_len,
    chain_ops_allow,
    op_hard_only,
    op_capacity,
  );
  let chain_ok = crate::chain_state::can_run_native_chain(
    false,
    has_linked_sqes,
    op_bit,
    chain_ops_bits,
    op_bit,
    hard_only_bits,
    2,
    max_chain_len,
    op_capacity,
    0,
    0,
    false,
    0,
  );
  assert(timed_ok == chain_ok);
}

fn verify_sleep_poll_timed_shorter_timeout_returns_timed_out(
  initial_sleep_nanos: u128,
  timeout_nanos: u128,
)
  requires
    timeout_nanos < initial_sleep_nanos,
{
  let poll1 = decide_sleep_poll_timed(initial_sleep_nanos, timeout_nanos, false);
  let poll2 = decide_sleep_poll_timed(poll1.next_sleep_nanos, timeout_nanos, true);
  assert(poll2.map_ok_to_timed_out);
}
}
