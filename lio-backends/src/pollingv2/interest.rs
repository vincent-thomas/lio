#[cfg(verus_keep_ghost)]
use vstd::prelude::*;

#[cfg_attr(verus_keep_ghost, verus_verify)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Interest {
  bits: u8,
}

#[cfg(verus_keep_ghost)]
verus! {
impl Interest {
  pub closed spec fn spec_bits(self) -> u8 {
    self.bits
  }
}

proof fn lemma_without_clears(a: u8, b: u8)
  ensures ((a & !b) & b) == 0u8
{
  assert(((a & !b) & b) == 0u8) by (bit_vector);
}

proof fn lemma_or_absorbs(a: u8, b: u8)
  ensures
    ((a | b) & a) == a,
    ((a | b) & b) == b,
{
  assert(((a | b) & a) == a && ((a | b) & b) == b) by (bit_vector);
}

proof fn lemma_interest_algebra(a: u8, b: u8)
  ensures
    (a | b) == (b | a),
    (a | a) == a,
    (a | 0u8) == a,
    (a & !a) == 0u8,
{
  assert(
    (a | b) == (b | a)
      && (a | a) == a
      && (a | 0u8) == a
      && (a & !a) == 0u8
  ) by (bit_vector);
}
}

impl Interest {
  pub const NONE: Self = Self { bits: 0 };
  pub const READ: Self = Self { bits: 1 << 0 };
  pub const WRITE: Self = Self { bits: 1 << 1 };

  #[cfg_attr(
    not(test),
    allow(dead_code, reason = "named by the poller contract tests")
  )]
  pub const READ_AND_WRITE: Self =
    Self { bits: Self::READ.bits | Self::WRITE.bits };

  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(res => ensures res == ((self.spec_bits() & 1u8) != 0))
  )]
  pub const fn is_readable(self) -> bool {
    self.bits & 1 != 0
  }

  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(res => ensures res == ((self.spec_bits() & 2u8) != 0))
  )]
  pub const fn is_writable(self) -> bool {
    self.bits & 2 != 0
  }

  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(res => ensures res == (self.spec_bits() == 0u8))
  )]
  pub const fn is_none(self) -> bool {
    self.bits == 0
  }

  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(res => ensures res == ((self.spec_bits() & other.spec_bits()) == other.spec_bits()))
  )]
  pub const fn contains(self, other: Self) -> bool {
    self.bits & other.bits == other.bits
  }

  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(res =>
      ensures
        res.spec_bits() == (self.spec_bits() & !other.spec_bits()),
        (res.spec_bits() & other.spec_bits()) == 0u8,
    )
  )]
  pub const fn without(self, other: Self) -> Self {
    #[cfg(verus_keep_ghost)]
    proof! { lemma_without_clears(self.bits, other.bits); }
    Self { bits: self.bits & !other.bits }
  }

  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(res =>
      ensures
        res.spec_bits() == (self.spec_bits() | other.spec_bits()),
        (res.spec_bits() & self.spec_bits()) == self.spec_bits(),
        (res.spec_bits() & other.spec_bits()) == other.spec_bits(),
    )
  )]
  pub const fn or(self, other: Self) -> Self {
    #[cfg(verus_keep_ghost)]
    proof! { lemma_or_absorbs(self.bits, other.bits); }
    Self { bits: self.bits | other.bits }
  }
}

#[cfg(not(verus_keep_ghost))]
impl std::ops::BitOr for Interest {
  type Output = Self;

  fn bitor(self, rhs: Self) -> Self::Output {
    self.or(rhs)
  }
}

#[cfg(not(verus_keep_ghost))]
impl std::ops::BitOrAssign for Interest {
  fn bitor_assign(&mut self, rhs: Self) {
    *self = self.or(rhs);
  }
}
