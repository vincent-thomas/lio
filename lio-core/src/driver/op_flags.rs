#[cfg(verus_keep_ghost)]
use vstd::prelude::*;

#[cfg_attr(verus_keep_ghost, verus_verify)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AbandonDecision {
  pub new_cancelled: bool,
  pub send_cancel: bool,
  pub release_now: bool,
}

#[cfg_attr(verus_keep_ghost, verus_verify)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CancelDecision {
  NoOp,
  SendBackendCancel,
  ImmediateCancel,
}

#[cfg_attr(
  verus_keep_ghost,
  verus_spec(res =>
    ensures
      in_backend ==> !res.release_now,
      !in_backend ==> res.release_now,
      res.send_cancel == (in_backend && !cancelled),
      in_backend ==> res.new_cancelled,
      !in_backend ==> res.new_cancelled == cancelled,
  )
)]
pub const fn decide_abandon(
  in_backend: bool,
  cancelled: bool,
) -> AbandonDecision {
  if in_backend {
    AbandonDecision {
      new_cancelled: true,
      send_cancel: !cancelled,
      release_now: false,
    }
  } else {
    AbandonDecision {
      new_cancelled: cancelled,
      send_cancel: false,
      release_now: true,
    }
  }
}

#[cfg_attr(
  verus_keep_ghost,
  verus_spec(res =>
    ensures
      (cancelled || already_done) ==> res == CancelDecision::NoOp,
      (!cancelled && !already_done && in_backend) ==> res == CancelDecision::SendBackendCancel,
      (!cancelled && !already_done && !in_backend) ==> res == CancelDecision::ImmediateCancel,
  )
)]
pub const fn decide_single_cancel(
  in_backend: bool,
  cancelled: bool,
  already_done: bool,
) -> CancelDecision {
  if cancelled || already_done {
    CancelDecision::NoOp
  } else if in_backend {
    CancelDecision::SendBackendCancel
  } else {
    CancelDecision::ImmediateCancel
  }
}
