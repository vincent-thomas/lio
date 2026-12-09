#[cfg(verus_keep_ghost)]
use vstd::prelude::*;

#[cfg_attr(
  verus_keep_ghost,
  verus_spec(res =>
    requires
      len < u32::MAX,
    ensures
      res == len + 1,
      res > 0,
  )
)]
pub const fn inc_group_len(len: u32) -> u32 {
  len + 1
}

#[cfg_attr(
  verus_keep_ghost,
  verus_spec(res =>
    requires
      len > 0,
    ensures
      res == len - 1,
      res < len,
  )
)]
pub const fn dec_group_len(len: u32) -> u32 {
  len - 1
}

#[cfg(verus_keep_ghost)]
verus! {
fn verify_group_push_remove_round_trip(len: u32)
  requires
    len < u32::MAX,
{
  let after_push = inc_group_len(len);
  let after_remove = dec_group_len(after_push);
  assert(after_remove == len);
}
}
