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

#[cfg_attr(
  verus_keep_ghost,
  verus_spec(res =>
    requires
      rem > 0,
    ensures
      res.0 == rem - 1,
      res.1 == (rem == 1),
      (res.0 == 0) <==> res.1,
  )
)]
pub const fn dec_batch_remaining(rem: u32) -> (u32, bool) {
  let next = rem - 1;
  (next, next == 0)
}

#[cfg_attr(
  verus_keep_ghost,
  verus_spec(res =>
    ensures
      res == (is_parent_dirty && old_parent != new_parent),
      res ==> is_parent_dirty,
      res ==> old_parent != new_parent,
      !is_parent_dirty ==> !res,
      old_parent == new_parent ==> !res,
  )
)]
pub const fn should_rescue_parent_dirty(
  is_parent_dirty: bool,
  old_parent: u64,
  new_parent: u64,
) -> bool {
  is_parent_dirty && old_parent != new_parent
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

fn verify_batch_wakes_only_on_last_completion(rem: u32)
  requires
    rem > 1,
{
  let (next, wake) = dec_batch_remaining(rem);
  assert(!wake);
  assert(next == rem - 1);
  let (zero, final_wake) = dec_batch_remaining(1);
  assert(zero == 0);
  assert(final_wake);
}
}
