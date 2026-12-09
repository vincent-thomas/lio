#[cfg(verus_keep_ghost)]
use vstd::prelude::*;

#[cfg_attr(verus_keep_ghost, verus_verify)]
#[derive(Copy, Clone, Eq, PartialEq)]
pub enum ChainMode {
  Undecided,
  Native,
  Sequential { aborted: bool },
}

#[cfg_attr(
  verus_keep_ghost,
  verus_spec(res =>
    ensures
      res != ChainMode::Undecided,
      (can_native && native_ok) ==> res == ChainMode::Native,
      !(can_native && native_ok) ==> res == (ChainMode::Sequential { aborted: false }),
  )
)]
pub const fn decide_chain_mode(can_native: bool, native_ok: bool) -> ChainMode {
  if can_native && native_ok {
    ChainMode::Native
  } else {
    ChainMode::Sequential { aborted: false }
  }
}

#[allow(dead_code)]
#[cfg_attr(
  verus_keep_ghost,
  verus_spec(res =>
    ensures
      aborted ==> res,
      (!aborted && !step_ok && !is_hard_link) ==> res,
      (!aborted && (step_ok || is_hard_link)) ==> !res,
  )
)]
pub const fn advance_sequential_abort(
  aborted: bool,
  step_ok: bool,
  is_hard_link: bool,
) -> bool {
  aborted || (!step_ok && !is_hard_link)
}

#[allow(dead_code)]
#[cfg_attr(
  verus_keep_ghost,
  verus_spec(res =>
    ensures
      res == (mode == ChainMode::Sequential { aborted: true }),
  )
)]
pub const fn should_skip_step(mode: ChainMode) -> bool {
  matches!(mode, ChainMode::Sequential { aborted: true })
}
