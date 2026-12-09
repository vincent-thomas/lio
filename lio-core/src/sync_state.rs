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

#[allow(dead_code)]
#[cfg_attr(
  verus_keep_ghost,
  verus_spec(res =>
    ensures
      res == (len < capacity),
  )
)]
pub const fn group_has_capacity(len: u32, capacity: u32) -> bool {
  len < capacity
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

fn verify_group_push_respects_capacity(len: u32, capacity: u32)
  requires
    len < capacity,
{
  let has_cap = group_has_capacity(len, capacity);
  assert(has_cap);
  let next = inc_group_len(len);
  assert(next <= capacity);
}
}
