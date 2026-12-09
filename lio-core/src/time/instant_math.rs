#[cfg(verus_keep_ghost)]
use vstd::prelude::*;

#[cfg_attr(
  verus_keep_ghost,
  verus_spec(res =>
    ensures
      res.is_some() == (later_ns >= earlier_ns),
      match res {
        Some(diff) => diff == later_ns - earlier_ns,
        None => later_ns < earlier_ns,
      }
  )
)]
pub const fn checked_duration_since_ns(
  later_ns: u64,
  earlier_ns: u64,
) -> Option<u64> {
  if later_ns >= earlier_ns { Some(later_ns - earlier_ns) } else { None }
}

#[cfg_attr(
  verus_keep_ghost,
  verus_spec(res =>
    ensures
      (later_ns <= earlier_ns) == (res == 0u64),
      later_ns >= earlier_ns ==> res == later_ns - earlier_ns,
  )
)]
#[allow(clippy::implicit_saturating_sub)]
pub const fn saturating_duration_since_ns(
  later_ns: u64,
  earlier_ns: u64,
) -> u64 {
  if later_ns >= earlier_ns { later_ns - earlier_ns } else { 0 }
}

#[cfg_attr(
  verus_keep_ghost,
  verus_spec(res =>
    ensures
      match res {
        Some(out) => out >= base_ns && out == base_ns + add_ns,
        None => add_ns > u64::MAX - base_ns,
      }
  )
)]
pub const fn checked_add_ns(base_ns: u64, add_ns: u64) -> Option<u64> {
  if add_ns <= u64::MAX - base_ns { Some(base_ns + add_ns) } else { None }
}

#[cfg_attr(
  verus_keep_ghost,
  verus_spec(res =>
    ensures
      res >= base_ns,
      add_ns <= u64::MAX - base_ns ==> res == base_ns + add_ns,
      add_ns > u64::MAX - base_ns ==> res == u64::MAX,
  )
)]
pub const fn saturating_add_ns(base_ns: u64, add_ns: u64) -> u64 {
  if add_ns <= u64::MAX - base_ns { base_ns + add_ns } else { u64::MAX }
}
