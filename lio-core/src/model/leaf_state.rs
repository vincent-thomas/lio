#[cfg(verus_keep_ghost)]
use vstd::prelude::*;

#[cfg_attr(verus_keep_ghost, verus_verify)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LeafPhaseTag {
  Init,
  Submitted,
  Done,
}

#[cfg_attr(
  verus_keep_ghost,
  verus_spec(res =>
    requires
      phase == LeafPhaseTag::Init,
    ensures
      res == LeafPhaseTag::Submitted,
  )
)]
pub const fn on_submit(phase: LeafPhaseTag) -> LeafPhaseTag {
  let _ = phase;
  LeafPhaseTag::Submitted
}

#[cfg_attr(
  verus_keep_ghost,
  verus_spec(res =>
    requires
      phase != LeafPhaseTag::Done,
    ensures
      res == LeafPhaseTag::Done,
  )
)]
pub const fn on_finish(phase: LeafPhaseTag) -> LeafPhaseTag {
  let _ = phase;
  LeafPhaseTag::Done
}

#[cfg_attr(
  verus_keep_ghost,
  verus_spec(res =>
    ensures
      (phase == LeafPhaseTag::Submitted) == res,
  )
)]
pub const fn needs_backend_cancel(phase: LeafPhaseTag) -> bool {
  matches!(phase, LeafPhaseTag::Submitted)
}
