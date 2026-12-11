#[cfg(verus_keep_ghost)]
use vstd::prelude::*;

use crate::backend::sys::Link;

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
    ensures
      matches!(edge, Link::Hard) ==> !res,
      (!prev_aborted && step_ok) ==> !res,
      (!prev_aborted && !step_ok && matches!(edge, Link::Soft)) ==> res,
      (prev_aborted && !matches!(edge, Link::Hard)) ==> res,
      matches!(edge, Link::None) ==> res == prev_aborted,
  )
)]
pub const fn next_sequential_aborted(
  prev_aborted: bool,
  step_ok: bool,
  edge: Link,
) -> bool {
  if prev_aborted {
    !matches!(edge, Link::Hard)
  } else {
    !step_ok && matches!(edge, Link::Soft)
  }
}

#[cfg_attr(
  verus_keep_ghost,
  verus_spec(ret =>
    ensures
      deferred_fds == 0 ==> ret,
      (deferred_fds > 0 && ret) ==> (
        has_fixed_files
        && (deferred_fds as int) + (auto_fds as int) <= (free_fds as int)
      ),
  )
)]
#[inline]
pub const fn can_run_native_fds(
  has_fixed_files: bool,
  deferred_fds: u32,
  auto_fds: u32,
  free_fds: usize,
) -> bool {
  if deferred_fds == 0 {
    true
  } else if !has_fixed_files {
    false
  } else {
    match (deferred_fds as usize).checked_add(auto_fds as usize) {
      Some(needed) => free_fds >= needed,
      None => false,
    }
  }
}
