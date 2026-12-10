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

#[cfg_attr(
  verus_keep_ghost,
  verus_spec(res =>
    requires
      !(is_soft && is_hard),
    ensures
      is_hard ==> !res,
      (!prev_aborted && step_ok) ==> !res,
      (!prev_aborted && !step_ok && is_soft) ==> res,
      (prev_aborted && !is_hard) ==> res,
      (!is_soft && !is_hard) ==> res == prev_aborted,
  )
)]
#[allow(clippy::fn_params_excessive_bools)]
pub const fn next_sequential_aborted(
  prev_aborted: bool,
  step_ok: bool,
  is_soft: bool,
  is_hard: bool,
) -> bool {
  if prev_aborted { !is_hard } else { !step_ok && is_soft }
}
