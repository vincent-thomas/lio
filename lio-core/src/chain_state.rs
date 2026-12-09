#[cfg(verus_keep_ghost)]
use vstd::prelude::*;

#[cfg_attr(verus_keep_ghost, verus_verify)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChainProgress {
  pub step_idx: usize,
  pub total_steps: usize,
  pub failed: bool,
}

#[cfg_attr(
  verus_keep_ghost,
  verus_spec(res =>
    ensures
      res.step_idx == 0,
      res.total_steps == total_steps,
      !res.failed,
      res.step_idx <= res.total_steps,
  )
)]
pub const fn new_chain(total_steps: usize) -> ChainProgress {
  ChainProgress { step_idx: 0, total_steps, failed: false }
}

#[cfg_attr(
  verus_keep_ghost,
  verus_spec(res =>
    requires
      state.step_idx < state.total_steps,
      !state.failed,
    ensures
      res.step_idx == state.step_idx + 1,
      res.total_steps == state.total_steps,
      res.step_idx <= res.total_steps,
      !res.failed,
  )
)]
pub const fn advance_step(state: ChainProgress) -> ChainProgress {
  ChainProgress {
    step_idx: state.step_idx + 1,
    total_steps: state.total_steps,
    failed: false,
  }
}

#[cfg_attr(
  verus_keep_ghost,
  verus_spec(res =>
    ensures
      res.failed,
      res.step_idx == state.step_idx,
      res.total_steps == state.total_steps,
  )
)]
pub const fn fail_chain(state: ChainProgress) -> ChainProgress {
  ChainProgress {
    step_idx: state.step_idx,
    total_steps: state.total_steps,
    failed: true,
  }
}

#[cfg_attr(
  verus_keep_ghost,
  verus_spec(res =>
    requires
      state.step_idx <= state.total_steps,
    ensures
      res == (state.failed || state.step_idx == state.total_steps),
  )
)]
pub const fn is_terminal(state: ChainProgress) -> bool {
  state.failed || state.step_idx == state.total_steps
}
