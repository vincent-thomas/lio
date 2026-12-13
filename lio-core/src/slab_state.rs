#[cfg(verus_keep_ghost)]
use vstd::prelude::*;

#[cfg_attr(verus_keep_ghost, verus_verify)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SlotStatus {
  Free,
  Occupied,
  Retired,
  Exhausted,
  Spent,
}

#[cfg_attr(verus_keep_ghost, verus_verify)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RemoveAction {
  Retired,
  PushFree,
  ReplaceSpare,
}

#[cfg_attr(verus_keep_ghost, verus_verify)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReleaseAction {
  PushFree,
  ReplaceSpare,
}

#[cfg_attr(verus_keep_ghost, verus_verify)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SlotMeta {
  pub generation: u32,
  pub status: SlotStatus,
}

#[cfg(verus_keep_ghost)]
verus! {
impl SlotMeta {
  pub open spec fn wf(self) -> bool {
    (self.status == SlotStatus::Retired ==> self.generation >= 1)
      && ((self.status == SlotStatus::Exhausted || self.status == SlotStatus::Spent)
        ==> self.generation == u32::MAX)
  }
}
}

#[cfg(verus_keep_ghost)]
verus! {
proof fn lemma_pack_unpack(slot: u32, generation: u32)
  ensures
    ((((generation as u64) << 32) | (slot as u64)) as u32) == slot,
    (((((generation as u64) << 32) | (slot as u64)) >> 32) as u32) == generation,
{
  assert(
    ((((generation as u64) << 32) | (slot as u64)) as u32) == slot
      && (((((generation as u64) << 32) | (slot as u64)) >> 32) as u32) == generation
  ) by (bit_vector);
}

proof fn lemma_unpack_pack(packed: u64)
  ensures
    ((((packed >> 32) as u32 as u64) << 32) | ((packed as u32) as u64)) == packed,
{
  assert(
    ((((packed >> 32) as u32 as u64) << 32) | ((packed as u32) as u64)) == packed
  ) by (bit_vector);
}

proof fn lemma_pack_key_injective(s1: u32, g1: u32, s2: u32, g2: u32)
  requires
    s1 != s2 || g1 != g2,
  ensures
    (((g1 as u64) << 32) | (s1 as u64)) != (((g2 as u64) << 32) | (s2 as u64)),
{
  assert(
    (s1 != s2 || g1 != g2)
      ==> ((((g1 as u64) << 32) | (s1 as u64)) != (((g2 as u64) << 32) | (s2 as u64)))
  ) by (bit_vector);
}
}

#[cfg_attr(
  verus_keep_ghost,
  verus_spec(res =>
    ensures
      (res as u32) == slot,
      ((res >> 32) as u32) == generation,
  )
)]
pub const fn pack_key(slot: u32, generation: u32) -> u64 {
  #[cfg(verus_keep_ghost)]
  proof! { lemma_pack_unpack(slot, generation); }
  ((generation as u64) << 32) | (slot as u64)
}

#[cfg_attr(
  verus_keep_ghost,
  verus_spec(res =>
    ensures
      (((res.1 as u64) << 32) | (res.0 as u64)) == packed,
  )
)]
pub const fn unpack_key(packed: u64) -> (u32, u32) {
  #[cfg(verus_keep_ghost)]
  proof! { lemma_unpack_pack(packed); }
  (packed as u32, (packed >> 32) as u32)
}

#[cfg_attr(
  verus_keep_ghost,
  verus_spec(res =>
    requires
      meta.wf(),
      meta.status == SlotStatus::Free,
    ensures
      res.wf(),
      res.status == SlotStatus::Occupied,
      res.generation == meta.generation,
  )
)]
pub const fn transition_allocate(meta: SlotMeta) -> SlotMeta {
  SlotMeta { generation: meta.generation, status: SlotStatus::Occupied }
}

#[cfg_attr(
  verus_keep_ghost,
  verus_spec(res =>
    requires
      meta.wf(),
      meta.status == SlotStatus::Occupied,
    ensures
      res.0.wf(),
      res.0.status != SlotStatus::Occupied,
      !wrap_generation ==> res.0.generation >= meta.generation,
      retire ==> (res.1 == RemoveAction::Retired),
      retire && meta.generation < u32::MAX ==> (
        res.0.status == SlotStatus::Retired && res.0.generation == meta.generation + 1
      ),
      retire && meta.generation == u32::MAX && !wrap_generation ==> (
        res.0.status == SlotStatus::Exhausted && res.0.generation == u32::MAX
      ),
      retire && meta.generation == u32::MAX && wrap_generation ==> (
        res.0.status == SlotStatus::Retired && res.0.generation == 1
      ),
      !retire && meta.generation < u32::MAX ==> (
        res.0.status == SlotStatus::Free
          && res.0.generation == meta.generation + 1
          && res.1 == RemoveAction::PushFree
      ),
      !retire && meta.generation == u32::MAX && !wrap_generation ==> (
        res.0.status == SlotStatus::Spent
          && res.0.generation == u32::MAX
          && res.1 == RemoveAction::ReplaceSpare
      ),
      !retire && meta.generation == u32::MAX && wrap_generation ==> (
        res.0.status == SlotStatus::Free
          && res.0.generation == 0
          && res.1 == RemoveAction::PushFree
      ),
  )
)]
pub const fn transition_remove(
  meta: SlotMeta,
  retire: bool,
  wrap_generation: bool,
) -> (SlotMeta, RemoveAction) {
  if retire {
    if meta.generation < u32::MAX {
      (
        SlotMeta {
          generation: meta.generation + 1,
          status: SlotStatus::Retired,
        },
        RemoveAction::Retired,
      )
    } else if wrap_generation {
      (
        SlotMeta { generation: 1, status: SlotStatus::Retired },
        RemoveAction::Retired,
      )
    } else {
      (
        SlotMeta { generation: meta.generation, status: SlotStatus::Exhausted },
        RemoveAction::Retired,
      )
    }
  } else if meta.generation < u32::MAX {
    (
      SlotMeta { generation: meta.generation + 1, status: SlotStatus::Free },
      RemoveAction::PushFree,
    )
  } else if wrap_generation {
    (
      SlotMeta { generation: 0, status: SlotStatus::Free },
      RemoveAction::PushFree,
    )
  } else {
    (
      SlotMeta { generation: meta.generation, status: SlotStatus::Spent },
      RemoveAction::ReplaceSpare,
    )
  }
}

#[cfg_attr(
  verus_keep_ghost,
  verus_spec(res =>
    requires
      meta.wf(),
      meta.status == SlotStatus::Retired || meta.status == SlotStatus::Exhausted,
    ensures
      res.0.wf(),
      meta.status == SlotStatus::Retired ==> (
        res.0.status == SlotStatus::Free
          && res.0.generation == meta.generation
          && res.1 == ReleaseAction::PushFree
      ),
      meta.status == SlotStatus::Exhausted ==> (
        res.0.status == SlotStatus::Spent
          && res.0.generation == meta.generation
          && res.1 == ReleaseAction::ReplaceSpare
      ),
  )
)]
pub const fn transition_release(meta: SlotMeta) -> (SlotMeta, ReleaseAction) {
  match meta.status {
    SlotStatus::Retired => (
      SlotMeta { generation: meta.generation, status: SlotStatus::Free },
      ReleaseAction::PushFree,
    ),
    SlotStatus::Exhausted => (
      SlotMeta { generation: meta.generation, status: SlotStatus::Spent },
      ReleaseAction::ReplaceSpare,
    ),
    SlotStatus::Free | SlotStatus::Occupied | SlotStatus::Spent => {
      unreachable!()
    }
  }
}
