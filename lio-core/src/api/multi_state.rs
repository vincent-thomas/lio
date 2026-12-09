#[cfg(verus_keep_ghost)]
use vstd::prelude::*;

#[cfg_attr(verus_keep_ghost, verus_verify)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MultiMode {
  NativeMultishot,
  SingleShotFallback,
  Stopped,
}

#[cfg_attr(verus_keep_ghost, verus_verify)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MultiNext {
  KeepPolling,
  Rearm,
  Finish,
}

#[cfg_attr(
  verus_keep_ghost,
  verus_spec(res =>
    ensures
      mode == MultiMode::Stopped ==> res == MultiMode::Stopped,
      mode == MultiMode::SingleShotFallback ==> res == MultiMode::SingleShotFallback,
      mode == MultiMode::NativeMultishot ==> res == MultiMode::SingleShotFallback,
  )
)]
pub const fn on_unsupported_multishot(mode: MultiMode) -> MultiMode {
  match mode {
    MultiMode::NativeMultishot | MultiMode::SingleShotFallback => {
      MultiMode::SingleShotFallback
    }
    MultiMode::Stopped => MultiMode::Stopped,
  }
}

#[cfg_attr(
  verus_keep_ghost,
  verus_spec(res =>
    ensures
      res.0 == MultiMode::Stopped ==> res.1 == MultiNext::Finish,
      (mode == MultiMode::Stopped || cancelled || fatal_error) ==> (
        res.0 == MultiMode::Stopped && res.1 == MultiNext::Finish
      ),
      (mode != MultiMode::Stopped && !cancelled && !fatal_error && has_more) ==> (
        res.0 == mode && res.1 == MultiNext::KeepPolling
      ),
      (mode != MultiMode::Stopped && !cancelled && !fatal_error && !has_more) ==> (
        res.0 == mode && res.1 == MultiNext::Rearm
      ),
  )
)]
pub const fn on_item_cqe(
  mode: MultiMode,
  has_more: bool,
  cancelled: bool,
  fatal_error: bool,
) -> (MultiMode, MultiNext) {
  if matches!(mode, MultiMode::Stopped) || cancelled || fatal_error {
    (MultiMode::Stopped, MultiNext::Finish)
  } else if has_more {
    (mode, MultiNext::KeepPolling)
  } else {
    (mode, MultiNext::Rearm)
  }
}
