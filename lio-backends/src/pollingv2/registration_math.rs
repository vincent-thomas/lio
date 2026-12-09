#[cfg(verus_keep_ghost)]
use vstd::prelude::*;

#[cfg_attr(verus_keep_ghost, verus_verify)]
pub const MAX_READ_MISSES: u8 = 6;

#[cfg_attr(verus_keep_ghost, verus_verify)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BackoffState {
  pub misses: u8,
  pub skip: u8,
}

#[cfg(verus_keep_ghost)]
verus! {
proof fn lemma_reg_key_round_trip(fd: i32, generation: u32)
  requires
    fd >= 0,
  ensures
    ((((fd as u32) as u64) | ((generation as u64) << 32)) as u32) as i32 == fd,
    ((((fd as u32) as u64) | ((generation as u64) << 32)) as u32) <= i32::MAX as u32,
{
  assert(
    fd >= 0 ==> (
      (((((fd as u32) as u64) | ((generation as u64) << 32)) as u32) as i32) == fd
        && ((((fd as u32) as u64) | ((generation as u64) << 32)) as u32) <= 0x7fff_ffffu32
    )
  ) by (bit_vector);
}

proof fn lemma_reg_key_distinguishes_gen(fd: i32, g1: u32, g2: u32)
  requires
    g1 != g2,
  ensures
    (((fd as u32) as u64) | ((g1 as u64) << 32))
      != (((fd as u32) as u64) | ((g2 as u64) << 32)),
{
  assert(
    g1 != g2 ==> (
      (((fd as u32) as u64) | ((g1 as u64) << 32))
        != (((fd as u32) as u64) | ((g2 as u64) << 32))
    )
  ) by (bit_vector);
}

proof fn lemma_shift_pos(n: u8)
  requires
    1 <= n <= 6,
  ensures
    (1u8 << n) >= 1u8,
{
  assert((1u8 <= n && n <= 6u8) ==> (1u8 << n) >= 1u8) by (bit_vector);
}
}

#[cfg_attr(
  verus_keep_ghost,
  verus_spec(res =>
    ensures
      res == (((fd as u32) as u64) | ((generation as u64) << 32)),
      fd >= 0 ==> ((res as u32) as i32 == fd && (res as u32) <= i32::MAX as u32),
  )
)]
pub const fn pack_registration_key(fd: i32, generation: u32) -> u64 {
  #[cfg(verus_keep_ghost)]
  proof! {
    if fd >= 0 {
      lemma_reg_key_round_trip(fd, generation);
    }
  }
  ((fd as u32) as u64) | ((generation as u64) << 32)
}

#[cfg_attr(
  verus_keep_ghost,
  verus_spec(res =>
    ensures
      ((key as u32) <= i32::MAX as u32) ==> res == Some((key as u32) as i32),
      ((key as u32) > i32::MAX as u32) ==> res == None::<i32>,
  )
)]
pub const fn unpack_key_fd(key: u64) -> Option<i32> {
  let lo = key as u32;
  if lo <= i32::MAX as u32 { Some(lo as i32) } else { None }
}

#[cfg_attr(
  verus_keep_ghost,
  verus_spec(res =>
    requires
      state.misses <= MAX_READ_MISSES,
    ensures
      1 <= res.misses <= MAX_READ_MISSES,
      res.skip == ((1u8 << res.misses) - 1),
  )
)]
pub const fn record_read_miss(state: BackoffState) -> BackoffState {
  let next_misses = if state.misses < MAX_READ_MISSES {
    state.misses + 1
  } else {
    MAX_READ_MISSES
  };
  #[cfg(verus_keep_ghost)]
  proof! { lemma_shift_pos(next_misses); }
  let skip = (1u8 << next_misses) - 1;
  BackoffState { misses: next_misses, skip }
}

#[cfg_attr(
  verus_keep_ghost,
  verus_spec(res =>
    ensures
      state.skip > 0 ==> (res.0.skip == state.skip - 1 && !res.1),
      state.skip == 0 ==> (res.0.skip == 0 && res.1),
      res.0.misses == state.misses,
  )
)]
pub const fn step_read_drained(state: BackoffState) -> (BackoffState, bool) {
  if state.skip > 0 {
    (BackoffState { misses: state.misses, skip: state.skip - 1 }, false)
  } else {
    (state, true)
  }
}
