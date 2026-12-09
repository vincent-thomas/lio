#[cfg(verus_keep_ghost)]
use vstd::prelude::*;

#[cfg_attr(verus_keep_ghost, verus_verify)]
#[allow(clippy::struct_excessive_bools)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OpFlags {
  pub in_backend: bool,
  pub completed: bool,
  pub cancelled: bool,
  pub abandoned: bool,
}

#[cfg_attr(verus_keep_ghost, verus_verify)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompleteAction {
  Deliver,
  DiscardAbandoned,
}

#[cfg_attr(verus_keep_ghost, verus_verify)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CancelAction {
  SendBackendCancel,
  NoOp,
}

#[cfg_attr(verus_keep_ghost, verus_verify)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AbandonAction {
  RetireUntilComplete,
  ReleaseNow,
}

#[cfg_attr(
  verus_keep_ghost,
  verus_spec(res =>
    ensures
      res.in_backend,
      !res.completed,
      !res.cancelled,
      !res.abandoned,
  )
)]
pub const fn submitted() -> OpFlags {
  OpFlags {
    in_backend: true,
    completed: false,
    cancelled: false,
    abandoned: false,
  }
}

#[cfg_attr(
  verus_keep_ghost,
  verus_spec(res =>
    requires
      flags.in_backend,
      !flags.completed,
    ensures
      !res.0.in_backend,
      res.0.completed,
      res.0.cancelled == flags.cancelled,
      res.0.abandoned == flags.abandoned,
      flags.abandoned ==> (res.1 == CompleteAction::DiscardAbandoned),
      !flags.abandoned ==> (res.1 == CompleteAction::Deliver),
  )
)]
pub const fn on_complete(flags: OpFlags) -> (OpFlags, CompleteAction) {
  let next = OpFlags {
    in_backend: false,
    completed: true,
    cancelled: flags.cancelled,
    abandoned: flags.abandoned,
  };
  let action = if flags.abandoned {
    CompleteAction::DiscardAbandoned
  } else {
    CompleteAction::Deliver
  };
  (next, action)
}

#[cfg_attr(
  verus_keep_ghost,
  verus_spec(res =>
    ensures
      res.0.cancelled,
      res.0.in_backend == flags.in_backend,
      res.0.completed == flags.completed,
      res.0.abandoned == flags.abandoned,
      (res.1 == CancelAction::SendBackendCancel)
        == (flags.in_backend && !flags.cancelled && !flags.completed),
  )
)]
pub const fn on_cancel(flags: OpFlags) -> (OpFlags, CancelAction) {
  let action = if flags.in_backend && !flags.cancelled && !flags.completed {
    CancelAction::SendBackendCancel
  } else {
    CancelAction::NoOp
  };
  let next = OpFlags {
    in_backend: flags.in_backend,
    completed: flags.completed,
    cancelled: true,
    abandoned: flags.abandoned,
  };
  (next, action)
}

#[cfg_attr(
  verus_keep_ghost,
  verus_spec(res =>
    ensures
      res.0.abandoned,
      res.0.in_backend == flags.in_backend,
      res.0.completed == flags.completed,
      res.0.cancelled == flags.cancelled,
      flags.in_backend ==> (res.1 == AbandonAction::RetireUntilComplete),
      !flags.in_backend ==> (res.1 == AbandonAction::ReleaseNow),
  )
)]
pub const fn on_abandon(flags: OpFlags) -> (OpFlags, AbandonAction) {
  let action = if flags.in_backend {
    AbandonAction::RetireUntilComplete
  } else {
    AbandonAction::ReleaseNow
  };
  let next = OpFlags {
    in_backend: flags.in_backend,
    completed: flags.completed,
    cancelled: flags.cancelled,
    abandoned: true,
  };
  (next, action)
}

#[cfg_attr(
  verus_keep_ghost,
  verus_spec(res =>
    ensures
      res ==> !flags.in_backend,
  )
)]
pub const fn can_reclaim(flags: OpFlags) -> bool {
  !flags.in_backend && (flags.completed || flags.abandoned)
}
