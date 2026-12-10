#[cfg(verus_keep_ghost)]
use vstd::prelude::*;

#[cfg(not(kani))]
#[cfg_attr(verus_keep_ghost, verus_verify)]
pub const LEVEL_BITS: u32 = 8;
#[cfg(kani)]
pub const LEVEL_BITS: u32 = 2;

#[cfg(not(kani))]
#[cfg_attr(verus_keep_ghost, verus_verify)]
pub const LEVEL_SIZE: usize = 256;
#[cfg(kani)]
pub const LEVEL_SIZE: usize = 4;

#[cfg(not(kani))]
#[cfg_attr(verus_keep_ghost, verus_verify)]
pub const LEVEL_MASK: u64 = 255;
#[cfg(kani)]
pub const LEVEL_MASK: u64 = 3;

#[cfg(not(kani))]
#[cfg_attr(verus_keep_ghost, verus_verify)]
pub const LEVELS: usize = 4;
#[cfg(kani)]
pub const LEVELS: usize = 2;

#[cfg(not(kani))]
#[cfg_attr(verus_keep_ghost, verus_verify)]
pub const LEVEL_WORDS: usize = LEVEL_SIZE / 64;
#[cfg(kani)]
pub const LEVEL_WORDS: usize = 1;

#[cfg(not(kani))]
#[cfg_attr(verus_keep_ghost, verus_verify)]
pub const LEVEL0_RANGE: u64 = 256;
#[cfg(kani)]
pub const LEVEL0_RANGE: u64 = 4;
#[cfg(not(kani))]
#[cfg_attr(verus_keep_ghost, verus_verify)]
pub const LEVEL1_RANGE: u64 = 65_536;
#[cfg(not(kani))]
#[cfg_attr(verus_keep_ghost, verus_verify)]
pub const LEVEL2_RANGE: u64 = 16_777_216;

#[cfg(verus_keep_ghost)]
verus! {
proof fn lemma_mask_lt_256(x: u64)
  ensures (x & 255u64) < 256u64
{
  assert((x & 255u64) < 256u64) by (bit_vector);
}

pub proof fn lemma_clear_lowest_bit(bits: u64)
  requires
    bits != 0,
  ensures
    (bits & sub(bits, 1u64)) < bits,
{
  assert(bits != 0u64 ==> (bits & sub(bits, 1u64)) < bits) by (bit_vector);
}

pub open spec fn bit_is_set(word: u64, bit: usize) -> bool {
  (word & (1u64 << (bit as u64))) != 0u64
}

pub proof fn lemma_mark_bit_set(word: u64, bit: usize)
  requires
    bit < 64,
  ensures
    bit_is_set(word | (1u64 << (bit as u64)), bit),
    forall|other: usize| other < 64 && other != bit ==>
      #[trigger] bit_is_set(word | (1u64 << (bit as u64)), other)
        == bit_is_set(word, other),
{
  let b = bit as u64;
  assert(b < 64u64 ==> ((word | (1u64 << b)) & (1u64 << b)) != 0u64) by (bit_vector);
  assert forall|other: usize| other < 64 && other != bit implies
    bit_is_set(word | (1u64 << (bit as u64)), other) == bit_is_set(word, other) by {
    let o = other as u64;
    assert(b < 64u64 && o < 64u64 && o != b ==>
      (((word | (1u64 << b)) & (1u64 << o)) != 0u64) == ((word & (1u64 << o)) != 0u64)
    ) by (bit_vector);
  };
}

pub proof fn lemma_unmark_bit_clear(word: u64, bit: usize)
  requires
    bit < 64,
  ensures
    !bit_is_set(word & !(1u64 << (bit as u64)), bit),
    forall|other: usize| other < 64 && other != bit ==>
      #[trigger] bit_is_set(word & !(1u64 << (bit as u64)), other)
        == bit_is_set(word, other),
{
  let b = bit as u64;
  assert(b < 64u64 ==> ((word & !(1u64 << b)) & (1u64 << b)) == 0u64) by (bit_vector);
  assert forall|other: usize| other < 64 && other != bit implies
    bit_is_set(word & !(1u64 << (bit as u64)), other) == bit_is_set(word, other) by {
    let o = other as u64;
    assert(b < 64u64 && o < 64u64 && o != b ==>
      (((word & !(1u64 << b)) & (1u64 << o)) != 0u64) == ((word & (1u64 << o)) != 0u64)
    ) by (bit_vector);
  };
}

pub proof fn lemma_ahead_zero_clears_range(word: u64, bit: usize)
  requires
    bit < 64,
    (word & (!0u64 << (bit as u64))) == 0u64,
  ensures
    forall|b: usize| bit <= b < 64 ==> !#[trigger] bit_is_set(word, b),
{
  let start = bit as u64;
  assert forall|b: usize| bit <= b < 64 implies !bit_is_set(word, b) by {
    let bi = b as u64;
    assert(
      start < 64u64 && start <= bi && bi < 64u64
        && (word & (!0u64 << start)) == 0u64
        ==> (word & (1u64 << bi)) == 0u64
    ) by (bit_vector);
  };
}

pub proof fn lemma_zero_word_clears_all(word: u64)
  requires
    word == 0u64,
  ensures
    forall|b: usize| b < 64 ==> !#[trigger] bit_is_set(word, b),
{
  assert forall|b: usize| b < 64 implies !bit_is_set(word, b) by {
    let bi = b as u64;
    assert(bi < 64u64 && word == 0u64 ==> (word & (1u64 << bi)) == 0u64) by (bit_vector);
  };
}

pub proof fn lemma_shifted_step_gt_tick(tick: u64, shift: u32, ahead: u64, slots: u64, at: u64)
  requires
    shift == 0u32 || shift == 8u32 || shift == 16u32 || shift == 24u32,
    slots as int == (tick >> shift) as int + ahead as int + 1,
    at as int == slots as int * (1u64 << shift) as int,
  ensures
    at > tick,
{
  let base_hi = (tick >> shift) as u128;
  let step = (1u64 << shift) as u128;
  assert(
    (shift == 0u32 || shift == 8u32 || shift == 16u32 || shift == 24u32)
      ==> ((tick >> shift) as u128 + 1u128) * ((1u64 << shift) as u128) > (tick as u128)
  ) by (bit_vector);
  assert((base_hi + 1u128) * step > tick as u128);
  assert(slots as int >= (tick >> shift) as int + 1);
  assert(
    (shift == 0u32 || shift == 8u32 || shift == 16u32 || shift == 24u32)
      ==> ((1u64 << shift) >= 1u64)
  ) by (bit_vector);
  assert(step >= 1);
  assert(at as int >= ((tick >> shift) as int + 1) * (step as int)) by (nonlinear_arith)
    requires
      at as int == slots as int * (step as int),
      slots as int >= (tick >> shift) as int + 1,
      step >= 1;
}
}

#[cfg_attr(
  verus_keep_ghost,
  verus_spec(res =>
    requires
      level < LEVELS,
    ensures
      res < LEVEL_SIZE,
  )
)]
pub const fn slot_for_level(tick: u64, level: usize) -> usize {
  let shift: u32 = LEVEL_BITS * (level as u32);
  let shifted = tick >> shift;
  #[cfg(verus_keep_ghost)]
  proof! { lemma_mask_lt_256(shifted); }
  (shifted & LEVEL_MASK) as usize
}

#[cfg_attr(
  verus_keep_ghost,
  verus_spec(res =>
    requires
      deadline_ticks >= current_tick,
    ensures
      res.0 < LEVELS,
      res.1 < LEVEL_SIZE,
  )
)]
pub const fn place_slot(
  current_tick: u64,
  deadline_ticks: u64,
) -> (usize, usize) {
  let delta = deadline_ticks - current_tick;
  #[cfg(not(kani))]
  let level: usize = if delta < LEVEL0_RANGE {
    0
  } else if delta < LEVEL1_RANGE {
    1
  } else if delta < LEVEL2_RANGE {
    2
  } else {
    3
  };
  #[cfg(kani)]
  let level: usize = if delta < LEVEL0_RANGE { 0 } else { 1 };
  let slot = slot_for_level(deadline_ticks, level);
  (level, slot)
}

#[cfg_attr(verus_keep_ghost, verifier::external_body)]
#[cfg_attr(
  verus_keep_ghost,
  verus_spec(ret =>
    requires
      word != 0u64,
    ensures
      ret < 64,
      bit_is_set(word, ret),
      forall|b: usize| b < ret ==> !#[trigger] bit_is_set(word, b),
  )
)]
#[inline]
pub const fn lowest_bit_index(word: u64) -> usize {
  word.trailing_zeros() as usize
}

#[cfg(kani)]
mod kani_proofs {
  use super::*;

  #[kani::proof]
  fn lowest_bit_index_exact() {
    let word: u64 = kani::any();
    kani::assume(word != 0);
    let idx = lowest_bit_index(word);
    assert!(idx < 64);
    assert!((word & (1u64 << idx)) != 0);
    let lower_mask = (1u64 << idx) - 1;
    assert!((word & lower_mask) == 0);
  }
}

#[cfg_attr(
  verus_keep_ghost,
  verus_spec(res =>
    requires
      slot < LEVEL_SIZE,
    ensures
      res.0 < 4,
      res.1 < 64,
      res.0 * 64 + res.1 == slot,
  )
)]
pub const fn slot_word_and_bit(slot: usize) -> (usize, usize) {
  (slot / 64, slot % 64)
}
