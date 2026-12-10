#[cfg(verus_keep_ghost)]
use vstd::prelude::*;

use core::alloc::AllocError;
use core::time::Duration;

use crate::alloc::AllocHandle;
use crate::verus_vec::AllocVec;

/// Unique identifier for a timer (matches operation ID).
pub type TimerId = u64;

/// Time resolution: 1ms per tick.
pub const TICK_MS: u64 = 1;

/// The time `ticks` ticks span.
#[cfg_attr(
  verus_keep_ghost,
  verus_spec(ret =>
    ensures
      super::dur_total_nanos(ret) == (ticks as nat) * 1_000_000nat,
  )
)]
#[inline]
pub fn ticks_duration(ticks: u64) -> Duration {
  Duration::from_millis(ticks * TICK_MS)
}

const ACTIVE_TIMER: usize = usize::MAX;
const EMPTY_TIMER: usize = usize::MAX - 1;

/// No timer: an empty slot of the wheel.
const NIL: u32 = u32::MAX;

use super::wheel_math::{LEVEL_BITS, LEVEL_SIZE, LEVEL_WORDS, LEVELS};

/// One level of the timing wheel.
///
/// Each slot holds a list of timers, threaded through the clock's timer
/// table: a timer is in one list while it is scheduled, and the wheel itself
/// never allocates.
#[derive(Debug)]
struct Wheel {
  /// The first timer of each slot's list, or [`NIL`].
  heads: [u32; LEVEL_SIZE],
  /// For each slot that holds timers, a tick none of them is due before:
  /// the earliest deadline put in the slot since it was last empty. A timer
  /// that leaves does not change it, so it can be earlier than any left.
  earliest: [u64; LEVEL_SIZE],
  /// Bit `s` is set while slot `s` holds timers.
  occupied: [u64; LEVEL_WORDS],
}

#[cfg(verus_keep_ghost)]
verus! {
spec fn count_occupied(timers: Seq<TimerSlot>, n: int) -> nat
  decreases n,
{
  if n <= 0 {
    0
  } else {
    count_occupied(timers, n - 1)
      + if timers[n - 1].entry.pending_index != EMPTY_TIMER { 1nat } else { 0nat }
  }
}

proof fn lemma_count_occupied_lt_when_empty(
  timers: Seq<TimerSlot>,
  n: int,
  empty_idx: int,
)
  requires
    0 <= empty_idx < n,
    n <= timers.len(),
    timers[empty_idx].entry.pending_index == EMPTY_TIMER,
  ensures
    count_occupied(timers, n) < n as nat,
  decreases n,
{
  if n - 1 == empty_idx {
    lemma_count_occupied_le(timers, n - 1);
  } else {
    lemma_count_occupied_lt_when_empty(timers, n - 1, empty_idx);
  }
}

proof fn lemma_count_occupied_le(timers: Seq<TimerSlot>, n: int)
  requires
    0 <= n <= timers.len(),
  ensures
    count_occupied(timers, n) <= n as nat,
  decreases n,
{
  if n > 0 {
    lemma_count_occupied_le(timers, n - 1);
  }
}

proof fn lemma_count_occupied_update(
  timers: Seq<TimerSlot>,
  n: int,
  idx: int,
  val: TimerSlot,
)
  requires
    0 <= n <= timers.len(),
    0 <= idx < timers.len(),
  ensures
    idx >= n ==> count_occupied(timers.update(idx, val), n) == count_occupied(timers, n),
    idx < n ==> count_occupied(timers.update(idx, val), n)
      + (if timers[idx].entry.pending_index != EMPTY_TIMER { 1nat } else { 0nat })
      == count_occupied(timers, n)
        + (if val.entry.pending_index != EMPTY_TIMER { 1nat } else { 0nat }),
  decreases n,
{
  if n > 0 {
    lemma_count_occupied_update(timers, n - 1, idx, val);
  }
}

proof fn lemma_count_occupied_extend_empty(
  old_timers: Seq<TimerSlot>,
  new_timers: Seq<TimerSlot>,
  n: int,
)
  requires
    old_timers.len() <= new_timers.len(),
    0 <= n <= new_timers.len(),
    forall|i: int| #![auto] 0 <= i < old_timers.len() ==> new_timers[i] == old_timers[i],
    forall|i: int| #![auto] old_timers.len() <= i < new_timers.len()
      ==> new_timers[i].entry.pending_index == EMPTY_TIMER,
  ensures
    n <= old_timers.len() ==> count_occupied(new_timers, n) == count_occupied(old_timers, n),
    n >= old_timers.len() ==> count_occupied(new_timers, n)
      == count_occupied(old_timers, old_timers.len() as int),
  decreases n,
{
  if n > 0 {
    lemma_count_occupied_extend_empty(old_timers, new_timers, n - 1);
  }
}

proof fn lemma_count_occupied_all_empty(timers: Seq<TimerSlot>, n: int)
  requires
    0 <= n <= timers.len(),
    forall|i: int| #![auto] 0 <= i < n ==> timers[i].entry.pending_index == EMPTY_TIMER,
  ensures
    count_occupied(timers, n) == 0,
  decreases n,
{
  if n > 0 {
    lemma_count_occupied_all_empty(timers, n - 1);
  }
}

fn empty_timer_map() -> (r: Ghost<Map<TimerId, u64>>)
  ensures
    r@ == Map::<TimerId, u64>::empty(),
{
  Ghost(Map::empty())
}

fn empty_slot_lists() -> (r: Ghost<Map<(int, int), Seq<u32>>>)
  ensures
    r@ == Map::<(int, int), Seq<u32>>::empty(),
{
  Ghost(Map::empty())
}

fn snapshot_slot_list(
  clock: &Clock,
  level: usize,
  slot: usize,
) -> (r: Ghost<Seq<u32>>)
  ensures
    r@ == clock.slot_list_at(level as int, slot as int),
{
  Ghost(clock.slot_list_at(level as int, slot as int))
}

fn snapshot_timers(clock: &Clock) -> (r: Ghost<Seq<TimerSlot>>)
  ensures
    r@ == clock.timers@,
{
  Ghost(clock.timers@)
}

fn snapshot_clock(clock: &Clock) -> (r: Ghost<Clock>)
  ensures
    r@ == *clock,
{
  Ghost(*clock)
}

fn ghost_u64(x: u64) -> (r: Ghost<u64>)
  ensures
    r@ == x,
{
  Ghost(x)
}

fn ghost_int(x: usize) -> (r: Ghost<int>)
  ensures
    r@ == x as int,
{
  Ghost(x as int)
}

fn ghost_singleton_set(x: u32) -> (r: Ghost<Set<u32>>)
  ensures
    r@ == Set::<u32>::empty().insert(x),
{
  Ghost(Set::empty().insert(x))
}

fn ghost_tail_set(s: Ghost<Seq<u32>>, start: usize) -> (r: Ghost<Set<u32>>)
  requires
    start <= s@.len(),
  ensures
    r@ == s@.subrange(start as int, s@.len() as int).to_set(),
{
  Ghost(s@.subrange(start as int, s@.len() as int).to_set())
}

#[verifier::opaque]
spec fn seq_unique(s: Seq<u32>) -> bool {
  s.no_duplicates()
}

proof fn lemma_seq_unique_empty()
  ensures
    seq_unique(Seq::<u32>::empty()),
{
  reveal(seq_unique);
}

proof fn lemma_seq_unique_neq(s: Seq<u32>, a: int, b: int)
  requires
    seq_unique(s),
    0 <= a < s.len(),
    0 <= b < s.len(),
    a != b,
  ensures
    s[a] != s[b],
{
  reveal(seq_unique);
}

proof fn lemma_seq_unique_push(s: Seq<u32>, x: u32)
  requires
    seq_unique(s),
    !s.contains(x),
  ensures
    seq_unique(s.push(x)),
{
  reveal(seq_unique);
  let ns = s.push(x);
  assert forall|a: int, b: int|
    0 <= a < ns.len() && 0 <= b < ns.len() && a != b
    implies ns[a] != ns[b] by {
    if a == s.len() {
      assert(s[b] != x);
    } else if b == s.len() {
      assert(s[a] != x);
    } else {
      assert(s[a] != s[b]);
    }
  };
}

proof fn lemma_seq_unique_remove(s: Seq<u32>, pos: int)
  requires
    seq_unique(s),
    0 <= pos < s.len(),
  ensures
    seq_unique(s.subrange(0, pos).add(s.subrange(pos + 1, s.len() as int))),
{
  reveal(seq_unique);
  let ns = s.subrange(0, pos).add(s.subrange(pos + 1, s.len() as int));
  assert forall|a: int, b: int|
    0 <= a < ns.len() && 0 <= b < ns.len() && a != b
    implies ns[a] != ns[b] by {
    let oa = if a < pos { a } else { a + 1 };
    let ob = if b < pos { b } else { b + 1 };
    assert(oa != ob);
    assert(ns[a] == s[oa]);
    assert(ns[b] == s[ob]);
  };
}

proof fn lemma_no_dup_bounded_len(s: Seq<u32>, bound: nat)
  requires
    seq_unique(s),
    forall|k: int| 0 <= k < s.len() ==> (s[k] as nat) < bound,
  ensures
    s.len() <= bound,
{
  reveal(seq_unique);
  let set = s.to_set();
  s.unique_seq_to_set();
  let full = bounded_u32_set(bound);
  lemma_bounded_u32_set_props(bound);
  assert(set.subset_of(full)) by {
    assert forall|x: u32| set.contains(x) implies full.contains(x) by {
      let k = choose|k: int| 0 <= k < s.len() && s[k] == x;
      assert((s[k] as nat) < bound);
    };
  };
  vstd::set_lib::lemma_len_subset(set, full);
}

proof fn lemma_subrange_to_set_remove_head(s: Seq<u32>, k: int)
  requires
    seq_unique(s),
    0 <= k < s.len(),
  ensures
    s.subrange(k, s.len() as int).to_set().contains(s[k]),
    s.subrange(k, s.len() as int).to_set().remove(s[k])
      =~= s.subrange(k + 1, s.len() as int).to_set(),
{
  reveal(seq_unique);
  let cur = s.subrange(k, s.len() as int);
  let nxt = s.subrange(k + 1, s.len() as int);
  assert(cur[0] == s[k]);
  assert forall|x: u32| #![auto]
    cur.to_set().remove(s[k]).contains(x) <==> nxt.to_set().contains(x) by {
    if cur.contains(x) && x != s[k] {
      let j = choose|j: int| 0 <= j < cur.len() && cur[j] == x;
      assert(j > 0);
      assert(nxt[j - 1] == x);
    }
    if nxt.contains(x) {
      let j = choose|j: int| 0 <= j < nxt.len() && nxt[j] == x;
      assert(cur[j + 1] == x);
      assert(s[k + 1 + j] != s[k]);
    }
  };
}

spec fn bounded_u32_set(bound: nat) -> Set<u32>
  decreases bound,
{
  if bound == 0 {
    Set::empty()
  } else if bound - 1 <= u32::MAX as nat {
    bounded_u32_set((bound - 1) as nat).insert((bound - 1) as u32)
  } else {
    bounded_u32_set((bound - 1) as nat)
  }
}

proof fn lemma_bounded_u32_set_props(bound: nat)
  ensures
    bounded_u32_set(bound).len() <= bound,
    forall|x: u32| (x as nat) < bound ==> #[trigger] bounded_u32_set(bound).contains(x),
  decreases bound,
{
  if bound > 0 {
    lemma_bounded_u32_set_props((bound - 1) as nat);
  }
}

impl Wheel {
  pub closed spec fn is_marked_spec(&self, slot: usize) -> bool {
    super::wheel_math::bit_is_set(self.occupied[(slot / 64) as int], slot % 64)
  }
}
}

#[cfg_attr(verus_keep_ghost, verus_verify)]
impl Wheel {
  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
      ensures
        forall|s: usize| #![trigger ret.heads[s as int]] #![trigger ret.is_marked_spec(s)]
          s < LEVEL_SIZE ==> ret.heads[s as int] == NIL && !ret.is_marked_spec(s),
    )
  )]
  const fn new() -> Self {
    let w = Self {
      heads: [NIL; LEVEL_SIZE],
      earliest: [0; LEVEL_SIZE],
      occupied: [0; LEVEL_WORDS],
    };
    #[cfg(verus_keep_ghost)]
    proof! {
      assert forall|s: usize| s < LEVEL_SIZE implies !w.is_marked_spec(s) by {
        let b = (s % 64) as u64;
        assert((0u64 & (1u64 << b)) == 0u64) by (bit_vector);
      };
    }
    w
  }

  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(
      requires
        slot < LEVEL_SIZE,
      ensures
        final(self).heads == old(self).heads,
        final(self).earliest == old(self).earliest,
        final(self).is_marked_spec(slot),
        forall|other: usize| #![auto] other < LEVEL_SIZE && other != slot
          ==> final(self).is_marked_spec(other) == old(self).is_marked_spec(other),
    )
  )]
  fn mark(&mut self, slot: usize) {
    let (word, bit) = super::wheel_math::slot_word_and_bit(slot);
    let old_word = self.occupied[word];
    self.occupied[word] = old_word | (1u64 << (bit as u64));
    #[cfg(verus_keep_ghost)]
    proof! {
      super::wheel_math::lemma_mark_bit_set(old_word, bit);
    }
  }

  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(
      requires
        slot < LEVEL_SIZE,
      ensures
        final(self).heads == old(self).heads,
        final(self).earliest == old(self).earliest,
        !final(self).is_marked_spec(slot),
        forall|other: usize| #![auto] other < LEVEL_SIZE && other != slot
          ==> final(self).is_marked_spec(other) == old(self).is_marked_spec(other),
    )
  )]
  fn unmark(&mut self, slot: usize) {
    let (word, bit) = super::wheel_math::slot_word_and_bit(slot);
    let old_word = self.occupied[word];
    self.occupied[word] = old_word & !(1u64 << (bit as u64));
    #[cfg(verus_keep_ghost)]
    proof! {
      super::wheel_math::lemma_unmark_bit_clear(old_word, bit);
    }
  }

  /// Whether slot `slot` is marked as holding timers.
  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
      requires
        slot < LEVEL_SIZE,
      ensures
        ret == self.is_marked_spec(slot),
    )
  )]
  fn is_marked(&self, slot: usize) -> bool {
    let (word, bit) = super::wheel_math::slot_word_and_bit(slot);
    self.occupied[word] & (1u64 << (bit as u64)) != 0
  }

  /// The first slot holding timers at or after `start`, going round.
  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
      requires
        start < LEVEL_SIZE,
      ensures
        match ret {
          Some(slot) => slot < LEVEL_SIZE
            && self.is_marked_spec(slot)
            && (forall|s: usize| s < LEVEL_SIZE
              && ((s as int - start as int + LEVEL_SIZE as int) % (LEVEL_SIZE as int))
                < ((slot as int - start as int + LEVEL_SIZE as int) % (LEVEL_SIZE as int))
              ==> !#[trigger] self.is_marked_spec(s)),
          None => forall|s: usize| s < LEVEL_SIZE ==> !#[trigger] self.is_marked_spec(s),
        },
    )
  )]
  #[allow(clippy::too_many_lines)]
  fn first_from(&self, start: usize) -> Option<usize> {
    let (word, bit) = super::wheel_math::slot_word_and_bit(start);
    let ahead = self.occupied[word] & (!0u64 << bit);
    if ahead != 0 {
      let tz = super::wheel_math::lowest_bit_index(ahead);
      #[cfg(verus_keep_ghost)]
      proof! {
        let wval = self.occupied[word as int];
        let b = bit as u64;
        let t = tz as u64;
        assert(b < 64u64 && t < 64u64 && ((wval & (!0u64 << b)) & (1u64 << t)) != 0u64
          ==> (wval & (1u64 << t)) != 0u64 && t >= b) by (bit_vector);
        let slot = word * 64 + tz;
        assert forall|s: usize| s < LEVEL_SIZE
          && ((s as int - start as int + LEVEL_SIZE as int) % (LEVEL_SIZE as int))
            < ((slot as int - start as int + LEVEL_SIZE as int) % (LEVEL_SIZE as int))
          implies !self.is_marked_spec(s) by {
          assert(start <= s && s < slot);
          assert((s / 64) == word);
          let sb = s % 64;
          assert(bit <= sb && sb < tz);
          assert(!super::wheel_math::bit_is_set(ahead, sb));
          let sbu = sb as u64;
          assert(b < 64u64 && b <= sbu && sbu < 64u64
            && ((wval & (!0u64 << b)) & (1u64 << sbu)) == 0u64
            ==> (wval & (1u64 << sbu)) == 0u64) by (bit_vector);
        };
      }
      return Some(word * 64 + tz);
    }
    #[cfg(verus_keep_ghost)]
    proof! {
      super::wheel_math::lemma_ahead_zero_clears_range(self.occupied[word as int], bit);
    }
    let words = self.occupied.len();
    let mut step = 1usize;
    #[cfg_attr(
      verus_keep_ghost,
      verus_spec(
        invariant
          words == LEVEL_WORDS,
          word < LEVEL_WORDS,
          bit < 64,
          start == word * 64 + bit,
          1 <= step <= LEVEL_WORDS + 1,
          forall|b: usize| bit <= b < 64 ==> !#[trigger] super::wheel_math::bit_is_set(self.occupied[word as int], b),
          forall|w: int| 0 <= w < words as int
            && (if w > word as int { w - word as int } else { words as int + w - word as int }) < step as int
            ==> #[trigger] self.occupied[w] == 0u64,
        decreases LEVEL_WORDS + 1 - step,
      )
    )]
    while step <= words {
      let at = (word + step) % words;
      let bits = self.occupied[at];
      if bits != 0 {
        let tz = super::wheel_math::lowest_bit_index(bits);
        #[cfg(verus_keep_ghost)]
        proof! {
          let slot = at * 64 + tz;
          assert forall|s: usize| s < LEVEL_SIZE
            && ((s as int - start as int + LEVEL_SIZE as int) % (LEVEL_SIZE as int))
              < ((slot as int - start as int + LEVEL_SIZE as int) % (LEVEL_SIZE as int))
            implies !self.is_marked_spec(s) by {
            let sw = s / 64;
            let sb = s % 64;
            if sw == word && sb >= bit {
              assert(!super::wheel_math::bit_is_set(self.occupied[word as int], sb));
            } else if sw == at {
              assert(sb < tz);
              assert(!super::wheel_math::bit_is_set(bits, sb));
            } else {
              assert(self.occupied[sw as int] == 0u64);
              super::wheel_math::lemma_zero_word_clears_all(self.occupied[sw as int]);
              assert(!super::wheel_math::bit_is_set(self.occupied[sw as int], sb));
            }
          };
        }
        return Some(at * 64 + tz);
      }
      step += 1;
    }
    #[cfg(verus_keep_ghost)]
    proof! {
      assert forall|s: usize| s < LEVEL_SIZE implies !self.is_marked_spec(s) by {
        let w = (s / 64) as int;
        let b = s % 64;
        assert(self.occupied[w] == 0u64);
        super::wheel_math::lemma_zero_word_clears_all(self.occupied[w]);
        assert(!super::wheel_math::bit_is_set(self.occupied[w], b));
      };
    }
    None
  }
}

/// Timer metadata for O(1) lookup.
#[derive(Debug, Clone, Copy)]
struct TimerEntry {
  deadline_ticks: u64,
  /// Index assigned in `pending_fire`, or `ACTIVE_TIMER` before expiration.
  /// Whether that index is still pending is determined by the drain cursor.
  pending_index: usize,
}

/// Occupant of one operation-store slot. The full generational ID tells a
/// timer from an older one that held the slot.
#[derive(Debug, Clone, Copy)]
struct TimerSlot {
  id: TimerId,
  entry: TimerEntry,
  /// Neighbours in the circular list of the wheel slot it is in, while it
  /// is scheduled.
  prev: u32,
  next: u32,
  /// That wheel slot: its level, then its index in the level.
  level: u8,
  slot: u8,
}

#[cfg_attr(verus_keep_ghost, verus_verify)]
impl TimerSlot {
  const EMPTY: Self = Self {
    id: 0,
    entry: TimerEntry { deadline_ticks: 0, pending_index: EMPTY_TIMER },
    prev: 0,
    next: 0,
    level: 0,
    slot: 0,
  };

  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
      ensures
        ret == (self.entry.pending_index != EMPTY_TIMER),
    )
  )]
  fn is_occupied(&self) -> bool {
    self.entry.pending_index != EMPTY_TIMER
  }
}

/// Pure timer-wheel clock with deterministic, manually-advanced time.
///
/// Scheduling, removing and firing a timer take constant time, and nothing
/// allocates once the timer table has room for every timer id in use.
#[cfg_attr(not(verus_keep_ghost), derive(Debug))]
pub struct Clock {
  levels: [Wheel; LEVELS],
  /// Current logical tick count.
  current_tick: u64,
  timers: AllocVec<TimerSlot>,
  timer_count: usize,
  /// Fired timers, in firing order, until they are delivered.
  pending_fire: AllocVec<TimerId>,
  pending_index: usize,
  pending_has_stale: bool,
  #[cfg(verus_keep_ghost)]
  model: Ghost<Map<TimerId, u64>>,
  #[cfg(verus_keep_ghost)]
  slot_lists: Ghost<Map<(int, int), Seq<u32>>>,
}

#[cfg(verus_keep_ghost)]
verus! {
spec fn slot_list_get(
  slot_lists: Map<(int, int), Seq<u32>>,
  l: int,
  s: int,
) -> Seq<u32> {
  if slot_lists.dom().contains((l, s)) {
    slot_lists[(l, s)]
  } else {
    Seq::empty()
  }
}

spec fn circ_next(k: int, len: int) -> int {
  if k + 1 < len { k + 1 } else { 0 }
}

spec fn circ_prev(k: int, len: int) -> int {
  if k > 0 { k - 1 } else { len - 1 }
}

spec fn slot_elem(list: Seq<u32>, k: int) -> u32 {
  list[k]
}

#[verifier::opaque]
spec fn slot_list_wf(
  levels: [Wheel; LEVELS],
  timers: Seq<TimerSlot>,
  slot_lists: Map<(int, int), Seq<u32>>,
  l: int,
  s: int,
  unlinked: Set<u32>,
) -> bool {
  let list = slot_list_get(slot_lists, l, s);
  seq_unique(list)
    && (list.len() == 0 <==> levels[l].heads[s] == NIL)
    && (list.len() > 0 ==> levels[l].heads[s] == list[0])
    && (forall|k: int| 0 <= k < list.len() ==> (
      (#[trigger] slot_elem(list, k) as int) < timers.len()
        && !unlinked.contains(list[k])
        && timers[list[k] as int].entry.pending_index == ACTIVE_TIMER
        && timers[list[k] as int].level as int == l
        && timers[list[k] as int].slot as int == s
        && timers[list[k] as int].next == list[circ_next(k, list.len() as int)]
        && timers[list[k] as int].prev == list[circ_prev(k, list.len() as int)]
        && levels[l].earliest[s] <= timers[list[k] as int].entry.deadline_ticks
    ))
}

proof fn lemma_slot_list_wf_empty(
  levels: [Wheel; LEVELS],
  timers: Seq<TimerSlot>,
  slot_lists: Map<(int, int), Seq<u32>>,
  l: int,
  s: int,
  unlinked: Set<u32>,
)
  requires
    0 <= l < LEVELS,
    0 <= s < LEVEL_SIZE,
    levels[l].heads[s] == NIL,
    slot_list_get(slot_lists, l, s) == Seq::<u32>::empty(),
  ensures
    slot_list_wf(levels, timers, slot_lists, l, s, unlinked),
{
  lemma_seq_unique_empty();
  reveal(slot_list_wf);
}

proof fn lemma_slot_list_wf_frame(
  old_levels: [Wheel; LEVELS],
  old_timers: Seq<TimerSlot>,
  old_lists: Map<(int, int), Seq<u32>>,
  new_levels: [Wheel; LEVELS],
  new_timers: Seq<TimerSlot>,
  new_lists: Map<(int, int), Seq<u32>>,
  l: int,
  s: int,
  old_unlinked: Set<u32>,
  new_unlinked: Set<u32>,
)
  requires
    0 <= l < LEVELS,
    0 <= s < LEVEL_SIZE,
    slot_list_wf(old_levels, old_timers, old_lists, l, s, old_unlinked),
    slot_list_get(new_lists, l, s) == slot_list_get(old_lists, l, s),
    new_levels[l].heads[s] == old_levels[l].heads[s],
    new_levels[l].earliest[s] == old_levels[l].earliest[s],
    new_timers.len() >= old_timers.len(),
    forall|k: int| 0 <= k < slot_list_get(old_lists, l, s).len() ==> (
      !new_unlinked.contains(#[trigger] slot_list_get(old_lists, l, s)[k])
        && new_timers[slot_list_get(old_lists, l, s)[k] as int]
          == old_timers[slot_list_get(old_lists, l, s)[k] as int]
    ),
  ensures
    slot_list_wf(new_levels, new_timers, new_lists, l, s, new_unlinked),
{
  reveal(slot_list_wf);
  let list = slot_list_get(old_lists, l, s);
  assert forall|k: int| 0 <= k < list.len() implies
    (#[trigger] slot_elem(list, k) as int) < new_timers.len()
      && !new_unlinked.contains(list[k])
      && new_timers[list[k] as int].entry.pending_index == ACTIVE_TIMER
      && new_timers[list[k] as int].level as int == l
      && new_timers[list[k] as int].slot as int == s
      && new_timers[list[k] as int].next == list[circ_next(k, list.len() as int)]
      && new_timers[list[k] as int].prev == list[circ_prev(k, list.len() as int)]
      && new_levels[l].earliest[s] <= new_timers[list[k] as int].entry.deadline_ticks
  by {
    assert(slot_elem(list, k) == list[k]);
  };
}

proof fn lemma_link_target_slot_wf(
  old_levels: [Wheel; LEVELS],
  old_timers: Seq<TimerSlot>,
  old_lists: Map<(int, int), Seq<u32>>,
  new_levels: [Wheel; LEVELS],
  new_timers: Seq<TimerSlot>,
  new_lists: Map<(int, int), Seq<u32>>,
  level: int,
  slot: int,
  this: u32,
  head: u32,
  prev: u32,
  deadline_ticks: u64,
  old_unlinked: Set<u32>,
)
  requires
    0 <= level < LEVELS,
    0 <= slot < LEVEL_SIZE,
    old_timers.len() < u32::MAX as usize,
    (this as int) < old_timers.len(),
    new_timers.len() == old_timers.len(),
    old_unlinked.contains(this),
    slot_list_wf(old_levels, old_timers, old_lists, level, slot, old_unlinked),
    head == old_levels[level].heads[slot],
    new_lists == old_lists.insert((level, slot), slot_list_get(old_lists, level, slot).push(this)),
    head == NIL ==> (
      prev == this
        && new_levels[level].heads[slot] == this
        && new_levels[level].earliest[slot] == deadline_ticks
        && new_timers[this as int].entry.pending_index == ACTIVE_TIMER
        && new_timers[this as int].entry.deadline_ticks == deadline_ticks
        && new_timers[this as int].level as int == level
        && new_timers[this as int].slot as int == slot
        && new_timers[this as int].prev == this
        && new_timers[this as int].next == this
    ),
    head != NIL ==> (
      (head as int) < old_timers.len()
        && prev == old_timers[head as int].prev
        && (prev as int) < old_timers.len()
        && new_levels[level].heads[slot] == head
        && new_levels[level].earliest[slot] <= old_levels[level].earliest[slot]
        && new_levels[level].earliest[slot] <= deadline_ticks
        && new_timers[this as int].entry.pending_index == ACTIVE_TIMER
        && new_timers[this as int].entry.deadline_ticks == deadline_ticks
        && new_timers[this as int].level as int == level
        && new_timers[this as int].slot as int == slot
        && new_timers[this as int].prev == prev
        && new_timers[this as int].next == head
        && new_timers[prev as int].next == this
        && new_timers[head as int].prev == this
        && (head != prev ==> new_timers[prev as int].prev == old_timers[prev as int].prev
          && new_timers[head as int].next == old_timers[head as int].next)
        && new_timers[prev as int].entry == old_timers[prev as int].entry
        && new_timers[prev as int].level == old_timers[prev as int].level
        && new_timers[prev as int].slot == old_timers[prev as int].slot
        && new_timers[head as int].entry == old_timers[head as int].entry
        && new_timers[head as int].level == old_timers[head as int].level
        && new_timers[head as int].slot == old_timers[head as int].slot
        && (forall|idx: int| #![auto]
          0 <= idx < old_timers.len() && idx != this as int && idx != head as int && idx != prev as int
            ==> new_timers[idx] == old_timers[idx])
    ),
  ensures
    slot_list_wf(new_levels, new_timers, new_lists, level, slot, old_unlinked.remove(this)),
{
  reveal(slot_list_wf);
  let old_list = slot_list_get(old_lists, level, slot);
  let new_list = old_list.push(this);
  let next_unlinked = old_unlinked.remove(this);
  assert(!old_list.contains(this)) by {
    if old_list.contains(this) {
      let k = choose|k: int| 0 <= k < old_list.len() && old_list[k] == this;
      assert(slot_elem(old_list, k) == this);
      assert(!old_unlinked.contains(old_list[k]));
    }
  };
  lemma_seq_unique_push(old_list, this);
  assert(new_list[0] == new_levels[level].heads[slot]);
  assert(new_levels[level].heads[slot] != NIL) by {
    if head == NIL {
      assert(this < u32::MAX);
    }
  };
  assert forall|k: int| 0 <= k < new_list.len() implies
    (#[trigger] slot_elem(new_list, k) as int) < new_timers.len()
      && !next_unlinked.contains(new_list[k])
      && new_timers[new_list[k] as int].entry.pending_index == ACTIVE_TIMER
      && new_timers[new_list[k] as int].level as int == level
      && new_timers[new_list[k] as int].slot as int == slot
      && new_timers[new_list[k] as int].next == new_list[circ_next(k, new_list.len() as int)]
      && new_timers[new_list[k] as int].prev == new_list[circ_prev(k, new_list.len() as int)]
      && new_levels[level].earliest[slot] <= new_timers[new_list[k] as int].entry.deadline_ticks
  by {
    if k == old_list.len() {
      assert(new_list[k] == this);
      if old_list.len() > 0 {
        assert(slot_elem(old_list, 0) == head);
        assert(slot_elem(old_list, old_list.len() - 1) == prev);
      }
    } else {
      assert(slot_elem(old_list, k) == old_list[k]);
      assert(new_list[k] == old_list[k]);
      assert(!old_unlinked.contains(old_list[k]));
      assert(old_list[k] != this);
      if old_list.len() == 1 {
        assert(k == 0);
        assert(slot_elem(old_list, 0) == head);
        assert(old_list[0] == prev);
      } else if k == 0 {
        assert(slot_elem(old_list, 0) == head);
        assert(slot_elem(old_list, old_list.len() - 1) == prev);
        lemma_seq_unique_neq(old_list, 0, old_list.len() - 1);
        assert(old_list[0] != prev);
      } else if k == old_list.len() - 1 {
        assert(slot_elem(old_list, 0) == head);
        assert(old_list[k] == prev);
        lemma_seq_unique_neq(old_list, 0, old_list.len() - 1);
        assert(old_list[k] != head);
      } else {
        assert(slot_elem(old_list, 0) == head);
        assert(slot_elem(old_list, old_list.len() - 1) == prev);
        lemma_seq_unique_neq(old_list, k, 0);
        lemma_seq_unique_neq(old_list, k, old_list.len() - 1);
        assert(old_list[k] != head);
        assert(old_list[k] != prev);
      }
    }
  };
}

proof fn lemma_unlink_target_slot_wf(
  old_levels: [Wheel; LEVELS],
  old_timers: Seq<TimerSlot>,
  old_lists: Map<(int, int), Seq<u32>>,
  new_levels: [Wheel; LEVELS],
  new_timers: Seq<TimerSlot>,
  new_lists: Map<(int, int), Seq<u32>>,
  level: int,
  slot: int,
  index: u32,
  pos: int,
)
  requires
    0 <= level < LEVELS,
    0 <= slot < LEVEL_SIZE,
    old_timers.len() < u32::MAX as usize,
    (index as int) < old_timers.len(),
    new_timers.len() == old_timers.len(),
    slot_list_wf(old_levels, old_timers, old_lists, level, slot, Set::empty()),
    0 <= pos < slot_list_get(old_lists, level, slot).len(),
    slot_list_get(old_lists, level, slot).len() >= 2,
    slot_list_get(old_lists, level, slot)[pos] == index,
    new_lists == old_lists.insert(
      (level, slot),
      slot_list_get(old_lists, level, slot).subrange(0, pos)
        .add(slot_list_get(old_lists, level, slot).subrange(pos + 1, slot_list_get(old_lists, level, slot).len() as int)),
    ),
    new_levels[level].earliest[slot] == old_levels[level].earliest[slot],
    new_levels[level].heads[slot] == if old_levels[level].heads[slot] == index {
      old_timers[index as int].next
    } else {
      old_levels[level].heads[slot]
    },
    new_timers[old_timers[index as int].prev as int].next == old_timers[index as int].next,
    new_timers[old_timers[index as int].next as int].prev == old_timers[index as int].prev,
    old_timers[index as int].prev != old_timers[index as int].next ==> (
      new_timers[old_timers[index as int].prev as int].prev == old_timers[old_timers[index as int].prev as int].prev
        && new_timers[old_timers[index as int].next as int].next == old_timers[old_timers[index as int].next as int].next
    ),
    new_timers[old_timers[index as int].prev as int].entry == old_timers[old_timers[index as int].prev as int].entry,
    new_timers[old_timers[index as int].prev as int].level == old_timers[old_timers[index as int].prev as int].level,
    new_timers[old_timers[index as int].prev as int].slot == old_timers[old_timers[index as int].prev as int].slot,
    new_timers[old_timers[index as int].next as int].entry == old_timers[old_timers[index as int].next as int].entry,
    new_timers[old_timers[index as int].next as int].level == old_timers[old_timers[index as int].next as int].level,
    new_timers[old_timers[index as int].next as int].slot == old_timers[old_timers[index as int].next as int].slot,
    forall|idx: int| #![auto]
      0 <= idx < old_timers.len()
        && idx != old_timers[index as int].prev as int
        && idx != old_timers[index as int].next as int
      ==> new_timers[idx] == old_timers[idx],
  ensures
    slot_list_wf(new_levels, new_timers, new_lists, level, slot, Set::<u32>::empty().insert(index)),
{
  reveal(slot_list_wf);
  let old_list = slot_list_get(old_lists, level, slot);
  let new_list = old_list.subrange(0, pos).add(old_list.subrange(pos + 1, old_list.len() as int));
  let cur = old_timers[index as int];
  let u_one = Set::<u32>::empty().insert(index);
  lemma_seq_unique_remove(old_list, pos);
  assert(slot_elem(old_list, pos) == index);
  assert(new_levels[level].heads[slot] == new_list[0]) by {
    if pos == 0 {
      assert(old_list[0] == index);
      assert(cur.next == old_list[1]);
      assert(new_list[0] == old_list[1]);
    } else {
      lemma_seq_unique_neq(old_list, 0, pos);
      assert(old_list[0] != index);
      assert(new_list[0] == old_list[0]);
    }
  };
  assert(new_levels[level].heads[slot] != NIL) by {
    let idx0 = if pos == 0 { 1int } else { 0int };
    assert(slot_elem(old_list, idx0) == old_list[idx0]);
    assert(new_list[0] == old_list[idx0]);
    assert((new_list[0] as int) < old_timers.len());
  };
  assert forall|k: int| 0 <= k < new_list.len() implies
    (#[trigger] slot_elem(new_list, k) as int) < new_timers.len()
      && !u_one.contains(new_list[k])
      && new_timers[new_list[k] as int].entry.pending_index == ACTIVE_TIMER
      && new_timers[new_list[k] as int].level as int == level
      && new_timers[new_list[k] as int].slot as int == slot
      && new_timers[new_list[k] as int].next == new_list[circ_next(k, new_list.len() as int)]
      && new_timers[new_list[k] as int].prev == new_list[circ_prev(k, new_list.len() as int)]
      && new_levels[level].earliest[slot] <= new_timers[new_list[k] as int].entry.deadline_ticks
  by {
    let ok = if k < pos { k } else { k + 1 };
    assert(slot_elem(old_list, ok) == old_list[ok]);
    assert(new_list[k] == old_list[ok]);
    assert(ok != pos);
    lemma_seq_unique_neq(old_list, ok, pos);
    assert(new_list[k] != index);
    let p_pos = circ_prev(pos, old_list.len() as int);
    let n_pos = circ_next(pos, old_list.len() as int);
    assert(cur.prev == old_list[p_pos]);
    assert(cur.next == old_list[n_pos]);
    if ok == p_pos {
      assert(new_list[circ_next(k, new_list.len() as int)] == cur.next);
    } else {
      lemma_seq_unique_neq(old_list, ok, p_pos);
    }
    if ok == n_pos {
      assert(new_list[circ_prev(k, new_list.len() as int)] == cur.prev);
    } else {
      lemma_seq_unique_neq(old_list, ok, n_pos);
    }
  };
}

proof fn lemma_fire_preserves_slot_lists(
  levels: [Wheel; LEVELS],
  pre_timers: Seq<TimerSlot>,
  post_timers: Seq<TimerSlot>,
  slot_lists: Map<(int, int), Seq<u32>>,
  idx: u32,
  prev_u: Set<u32>,
  tail: Set<u32>,
)
  requires
    (idx as int) < pre_timers.len(),
    post_timers.len() == pre_timers.len(),
    prev_u.contains(idx),
    tail =~= prev_u.remove(idx),
    forall|i: int| #![auto] 0 <= i < pre_timers.len() && i != idx as int
      ==> post_timers[i] == pre_timers[i],
    forall|l: int, s: int| 0 <= l < LEVELS && 0 <= s < LEVEL_SIZE
      ==> #[trigger] slot_list_wf(levels, pre_timers, slot_lists, l, s, prev_u),
  ensures
    forall|l: int, s: int| 0 <= l < LEVELS && 0 <= s < LEVEL_SIZE
      ==> #[trigger] slot_list_wf(levels, post_timers, slot_lists, l, s, tail),
{
  assert forall|l: int, s: int|
    0 <= l < LEVELS && 0 <= s < LEVEL_SIZE
    implies #[trigger] slot_list_wf(levels, post_timers, slot_lists, l, s, tail) by {
    assert(slot_list_wf(levels, pre_timers, slot_lists, l, s, prev_u));
    let cur_list = slot_list_get(slot_lists, l, s);
    assert forall|k: int| 0 <= k < cur_list.len() implies
      !tail.contains(#[trigger] cur_list[k])
        && post_timers[cur_list[k] as int] == pre_timers[cur_list[k] as int]
    by {
      reveal(slot_list_wf);
      assert(slot_elem(cur_list, k) == cur_list[k]);
      assert(!prev_u.contains(cur_list[k]));
      assert(cur_list[k] != idx);
    };
    lemma_slot_list_wf_frame(
      levels, pre_timers, slot_lists,
      levels, post_timers, slot_lists,
      l, s, prev_u, tail,
    );
  };
}

spec fn timer_placed_for_tick(timer: TimerSlot, tick: u64) -> bool {
  timer.slot as usize
    == super::wheel_math::slot_for_level_spec(timer.entry.deadline_ticks, timer.level as int)
    && timer.entry.deadline_ticks >= tick
    && (tick < u64::MAX ==>
      super::wheel_math::pos_for_level_spec(timer.entry.deadline_ticks, timer.level as int)
        > super::wheel_math::pos_for_level_spec(tick, timer.level as int))
}

spec fn slot_earliest_for_tick(earliest: u64, level: int, slot: int, tick: u64) -> bool {
  slot as usize == super::wheel_math::slot_for_level_spec(earliest, level)
    && earliest >= tick
    && (tick < u64::MAX ==>
      super::wheel_math::pos_for_level_spec(earliest, level)
        > super::wheel_math::pos_for_level_spec(tick, level))
}

#[verifier::opaque]
spec fn all_slots_earliest_wf(
  levels: [Wheel; LEVELS],
  current_tick: u64,
  placed_tick: u64,
  processed_levels: int,
) -> bool {
  forall|l: int, s: int|
    0 <= l < LEVELS && 0 <= s < LEVEL_SIZE
      && #[trigger] levels[l].heads[s] != NIL ==>
        slot_earliest_for_tick(
          levels[l].earliest[s],
          l,
          s,
          if l < processed_levels { current_tick } else { placed_tick },
        )
}

#[verifier::opaque]
spec fn pending_no_stale_wf(
  pending_has_stale: bool,
  pending_index: usize,
  pending_fire: Seq<TimerId>,
  timers: Seq<TimerSlot>,
) -> bool {
  !pending_has_stale ==> (forall|k: int|
    pending_index as int <= k < pending_fire.len() ==> ({
      let id = #[trigger] pending_fire[k];
      let idx = (id as u32) as int;
      idx < timers.len()
        && timers[idx].id == id
        && timers[idx].entry.pending_index as int == k
    }))
}

#[verifier::opaque]
spec fn all_timers_within_turn(timers: Seq<TimerSlot>, tick: u64, unlinked: Set<u32>) -> bool {
  forall|i: int|
    0 <= i < timers.len()
      && #[trigger] timers[i].entry.pending_index == ACTIVE_TIMER
      && !unlinked.contains(i as u32)
      && (timers[i].level as int) < LEVELS - 1
    ==> super::wheel_math::pos_for_level_spec(timers[i].entry.deadline_ticks, timers[i].level as int) as int
      <= super::wheel_math::pos_for_level_spec(tick, timers[i].level as int) as int
        + (if timers[i].level == 0 { (LEVEL_SIZE - 1) as int } else { LEVEL_SIZE as int })
}

impl Clock {
  pub closed spec fn current_tick_spec(&self) -> u64 {
    self.current_tick
  }

  pub closed spec fn pending_is_live_spec(&self, index: int) -> bool {
    0 <= index < self.pending_fire@.len() && ({
      let id = self.pending_fire@[index];
      let idx = (id as u32) as int;
      idx < self.timers@.len()
        && self.timers@[idx].id == id
        && self.timers@[idx].entry.pending_index == index
    })
  }

  pub closed spec fn is_undelivered_spec(&self, id: TimerId) -> bool {
    let idx = (id as u32) as int;
    0 <= idx < self.timers@.len()
      && self.timers@[idx].id == id
      && self.timers@[idx].entry.pending_index != EMPTY_TIMER
      && self.timers@[idx].entry.pending_index != ACTIVE_TIMER
      && self.pending_index <= self.timers@[idx].entry.pending_index
      && (self.timers@[idx].entry.pending_index as int) < self.pending_fire@.len()
      && self.pending_fire@[self.timers@[idx].entry.pending_index as int] == id
  }

  pub closed spec fn is_active_spec(&self, id: TimerId) -> bool {
    self.model@.dom().contains(id)
      && ((id as u32) as int) < self.timers@.len()
      && self.timers@[(id as u32) as int].id == id
      && self.timers@[(id as u32) as int].entry.pending_index == ACTIVE_TIMER
  }

  pub closed spec fn has_expired_spec(&self) -> bool {
    self.pending_index < self.pending_fire@.len()
  }

  pub closed spec fn pending_index_spec(&self) -> usize {
    self.pending_index
  }

  pub closed spec fn pending_len_spec(&self) -> nat {
    self.pending_fire@.len()
  }

  pub closed spec fn slot_list_at(&self, l: int, s: int) -> Seq<u32> {
    slot_list_get(self.slot_lists@, l, s)
  }

  pub closed spec fn wf_at(
    &self,
    unlinked: Set<u32>,
    placed_tick: u64,
    processed_levels: int,
  ) -> bool {
    self.timers@.len() < u32::MAX as usize
      && self.pending_index <= self.pending_fire@.len()
      && self.pending_fire@.len() <= EMPTY_TIMER
      && self.timer_count as nat == self.model@.dom().len()
      && self.timer_count as nat == count_occupied(self.timers@, self.timers@.len() as int)
      && (forall|l: int, s: usize|
        0 <= l < LEVELS && s < LEVEL_SIZE ==> (
          (self.levels[l].is_marked_spec(s)
            <==> #[trigger] self.levels[l].heads[s as int] != NIL)
            && (self.levels[l].heads[s as int] != NIL ==> (
              (self.levels[l].heads[s as int] as int) < self.timers@.len()
            ))
        ))
      && (forall|l: int, s: int|
        0 <= l < LEVELS && 0 <= s < LEVEL_SIZE ==>
          #[trigger] slot_list_wf(self.levels, self.timers@, self.slot_lists@, l, s, unlinked))
      && all_slots_earliest_wf(self.levels, self.current_tick, placed_tick, processed_levels)
      && pending_no_stale_wf(self.pending_has_stale, self.pending_index, self.pending_fire@, self.timers@)
      && (forall|i: int| #![auto]
        0 <= i < self.timers@.len() ==> (
          (self.timers@[i].prev as int) < self.timers@.len()
            && (self.timers@[i].next as int) < self.timers@.len()
        ))
      && (forall|i: int|
        0 <= i < self.timers@.len()
          && #[trigger] self.timers@[i].entry.pending_index != EMPTY_TIMER ==> (
            ((self.timers@[i].id as u32) as int) == i
              && self.model@.dom().contains(self.timers@[i].id)
          ))
      && (forall|i: int|
        0 <= i < self.timers@.len()
          && #[trigger] self.timers@[i].entry.pending_index == ACTIVE_TIMER ==> (
            (self.timers@[i].level as int) < LEVELS
              && (self.timers@[i].slot as int) < LEVEL_SIZE
              && (!unlinked.contains(i as u32) ==> (
                self.slot_list_at(self.timers@[i].level as int, self.timers@[i].slot as int).contains(i as u32)
                  && timer_placed_for_tick(
                    self.timers@[i],
                    if (self.timers@[i].level as int) < processed_levels {
                      self.current_tick
                    } else {
                      placed_tick
                    },
                  )
              ))
          ))
      && all_timers_within_turn(self.timers@, self.current_tick, unlinked)
      && (forall|i: int|
        0 <= i < self.timers@.len()
          && #[trigger] self.timers@[i].entry.pending_index != EMPTY_TIMER
          && self.timers@[i].entry.pending_index != ACTIVE_TIMER ==> (
            self.timers@[i].entry.deadline_ticks <= self.current_tick
          ))
      && (forall|id: TimerId| #[trigger] self.model@.dom().contains(id) ==> (
        ((id as u32) as int) < self.timers@.len()
          && self.timers@[(id as u32) as int].entry.pending_index != EMPTY_TIMER
          && self.timers@[(id as u32) as int].id == id
          && self.model@[id] == self.timers@[(id as u32) as int].entry.deadline_ticks
      ))
  }

  pub closed spec fn wf_except(&self, unlinked: Set<u32>) -> bool {
    self.wf_at(unlinked, self.current_tick, LEVELS as int)
  }

  pub closed spec fn wf(&self) -> bool {
    self.wf_except(Set::empty())
  }

  pub proof fn lemma_active_in_dom(&self)
    requires
      self.wf(),
    ensures
      forall|id: TimerId| #[trigger] self.is_active_spec(id) ==> self@.dom().contains(id),
  {}
}

impl View for Clock {
  type V = Map<TimerId, u64>;

  closed spec fn view(&self) -> Map<TimerId, u64> {
    self.model@
  }
}
}

#[cfg_attr(verus_keep_ghost, verus_verify)]
impl Clock {
  #[allow(clippy::question_mark, clippy::too_many_lines)]
  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
      ensures
        match ret {
          Ok(c) => c.wf()
            && c.current_tick_spec() == 0
            && c@ =~= Map::empty(),
          Err(_) => true,
        },
    )
  )]
  pub fn with_capacity_in(
    capacity: usize,
    alloc: AllocHandle,
  ) -> Result<Self, AllocError> {
    if capacity >= u32::MAX as usize {
      return Err(AllocError);
    }
    let mut timers =
      match AllocVec::try_with_capacity_in(capacity, alloc.clone()) {
        Ok(v) => v,
        Err(e) => return Err(e),
      };
    let mut rem = capacity;
    #[cfg_attr(
      verus_keep_ghost,
      verus_spec(
        invariant
          rem <= capacity,
          timers@.len() == capacity - rem,
          forall|i: int| #![auto] 0 <= i < timers@.len()
            ==> timers@[i].entry.pending_index == EMPTY_TIMER
              && timers@[i].prev == 0
              && timers@[i].next == 0,
        decreases rem,
      )
    )]
    while rem > 0 {
      timers.push(TimerSlot::EMPTY);
      rem -= 1;
    }
    #[cfg(verus_keep_ghost)]
    proof! {
      lemma_count_occupied_all_empty(timers@, timers@.len() as int);
      assert(all_timers_within_turn(timers@, 0u64, Set::empty())) by {
        reveal(all_timers_within_turn);
      };
    }
    let pending_fire = match AllocVec::try_with_capacity_in(capacity, alloc) {
      Ok(v) => v,
      Err(e) => return Err(e),
    };
    #[cfg(not(kani))]
    let levels = [Wheel::new(), Wheel::new(), Wheel::new(), Wheel::new()];
    #[cfg(kani)]
    let levels = [Wheel::new(), Wheel::new()];
    let clock = Self {
      levels,
      current_tick: 0,
      timers,
      timer_count: 0,
      pending_fire,
      pending_index: 0,
      pending_has_stale: false,
      #[cfg(verus_keep_ghost)]
      model: empty_timer_map(),
      #[cfg(verus_keep_ghost)]
      slot_lists: empty_slot_lists(),
    };
    #[cfg(verus_keep_ghost)]
    proof! {
      assert forall|l: int, s: usize|
        0 <= l < LEVELS && s < LEVEL_SIZE
        implies (clock.levels[l].is_marked_spec(s) <==> #[trigger] clock.levels[l].heads[s as int] != NIL)
          && (clock.levels[l].heads[s as int] != NIL ==> (clock.levels[l].heads[s as int] as int) < clock.timers@.len())
      by {
        if l == 0 {
          assert(clock.levels[0].heads[s as int] == NIL);
        } else if l == 1 {
          assert(clock.levels[1].heads[s as int] == NIL);
        } else if l == 2 {
          assert(clock.levels[2].heads[s as int] == NIL);
        } else {
          assert(clock.levels[3].heads[s as int] == NIL);
        }
      };
      assert forall|l: int, s: int|
        0 <= l < LEVELS && 0 <= s < LEVEL_SIZE
        implies #[trigger] slot_list_wf(clock.levels, clock.timers@, clock.slot_lists@, l, s, Set::empty())
      by {
        assert(clock.levels[l].heads[s] == NIL);
        assert(slot_list_get(clock.slot_lists@, l, s) == Seq::<u32>::empty());
        lemma_slot_list_wf_empty(clock.levels, clock.timers@, clock.slot_lists@, l, s, Set::empty());
      };
      assert(all_slots_earliest_wf(clock.levels, clock.current_tick, clock.current_tick, LEVELS as int)) by {
        reveal(all_slots_earliest_wf);
      };
      assert(pending_no_stale_wf(clock.pending_has_stale, clock.pending_index, clock.pending_fire@, clock.timers@)) by {
        reveal(pending_no_stale_wf);
      };
    }
    Ok(clock)
  }

  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
      ensures
        ret == self.current_tick_spec(),
    )
  )]
  #[inline]
  pub const fn current_tick(&self) -> u64 {
    self.current_tick
  }

  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
      requires
        self.wf(),
      ensures
        ret == (self@.dom().len() == 0),
    )
  )]
  #[inline]
  pub const fn is_empty(&self) -> bool {
    self.timer_count == 0
  }

  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
      requires
        self.wf(),
      ensures
        ret as nat == self@.dom().len(),
    )
  )]
  #[inline]
  pub(crate) const fn len(&self) -> usize {
    self.timer_count
  }

  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
      ensures
        ret == (index >= self.pending_index
          && index < self.pending_fire@.len()
          && self.pending_fire@[index as int] == id),
    )
  )]
  #[inline]
  fn pending_is_undelivered(&self, id: TimerId, index: usize) -> bool {
    index >= self.pending_index
      && index < self.pending_fire.len()
      && *self.pending_fire.at(index) == id
  }

  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
      requires
        index < self.pending_fire@.len(),
      ensures
        ret == self.pending_is_live_spec(index as int),
    )
  )]
  fn pending_is_live(&self, index: usize) -> bool {
    let id = *self.pending_fire.at(index);
    let idx = (id as u32) as usize;
    if idx < self.timers.len() {
      let timer = self.timers.at(idx);
      timer.id == id && timer.entry.pending_index == index
    } else {
      false
    }
  }

  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
      requires
        old(self).wf(),
      ensures
        final(self).wf(),
        final(self)@ == old(self)@,
        final(self).current_tick == old(self).current_tick,
        forall|other: TimerId| #[trigger] final(self).is_active_spec(other)
          == old(self).is_active_spec(other),
        match ret {
          Some(id) => old(self)@.dom().contains(id)
            && old(self)@[id] <= old(self).current_tick_spec()
            && old(self).is_undelivered_spec(id)
            && !final(self).is_undelivered_spec(id)
            && (forall|other: TimerId| other != id
              ==> #[trigger] final(self).is_undelivered_spec(other)
                == old(self).is_undelivered_spec(other))
            && final(self).pending_index_spec() > old(self).pending_index_spec()
            && final(self).pending_len_spec() == old(self).pending_len_spec(),
          None => !final(self).has_expired_spec()
            && (forall|id: TimerId| !#[trigger] old(self).is_undelivered_spec(id))
            && (forall|id: TimerId| !#[trigger] final(self).is_undelivered_spec(id)),
        },
    )
  )]
  #[allow(clippy::too_many_lines)]
  #[inline]
  fn pop_expired(&mut self) -> Option<TimerId> {
    let mut index = self.pending_index;
    let len = self.pending_fire.len();
    #[cfg_attr(
      verus_keep_ghost,
      verus_spec(
        invariant
          self.wf(),
          self@ == old(self)@,
          self.timers@ == old(self).timers@,
          self.pending_fire@ == old(self).pending_fire@,
          self.current_tick == old(self).current_tick,
          len == self.pending_fire@.len(),
          old(self).pending_index <= index <= len,
          self.pending_index == index,
          forall|k: int| old(self).pending_index as int <= k < index as int
            ==> !#[trigger] old(self).pending_is_live_spec(k),
        decreases len - index,
      )
    )]
    while index < len {
      let id = *self.pending_fire.at(index);
      let live = self.pending_is_live(index);
      if !live {
        #[cfg(verus_keep_ghost)]
        proof! {
          reveal(pending_no_stale_wf);
          assert(self.pending_fire@[index as int] == id);
        }
        assert!(
          self.pending_has_stale,
          "clock: delivering stale timer {id}, which is not marked stale"
        );
      }
      self.pending_index = index + 1;
      #[cfg(verus_keep_ghost)]
      proof! {
        reveal(pending_no_stale_wf);
      }
      if live {
        #[cfg(verus_keep_ghost)]
        proof! {
          assert forall|other: TimerId| other != id implies
            #[trigger] self.is_undelivered_spec(other) == old(self).is_undelivered_spec(other)
          by {
            if old(self).is_undelivered_spec(other) {
              let k = old(self).timers@[(other as u32) as int].entry.pending_index as int;
              assert(old(self).pending_is_live_spec(k));
              assert(k >= index as int);
              assert(k != index as int) by {
                if k == index as int {
                  assert(old(self).pending_fire@[k] == id);
                }
              };
            }
          };
        }
        return Some(id);
      }
      index += 1;
    }
    #[cfg(verus_keep_ghost)]
    proof! {
      assert forall|id: TimerId| !#[trigger] old(self).is_undelivered_spec(id) by {
        if old(self).is_undelivered_spec(id) {
          let k = old(self).timers@[(id as u32) as int].entry.pending_index as int;
          assert(old(self).pending_is_live_spec(k));
        }
      };
    }
    self.pending_fire.clear();
    self.pending_index = 0;
    self.pending_has_stale = false;
    #[cfg(verus_keep_ghost)]
    proof! {
      reveal(pending_no_stale_wf);
    }
    None
  }

  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(res =>
      requires
        deadline_ticks >= self.current_tick,
      ensures
        res.0 < LEVELS,
        res.1 < LEVEL_SIZE,
        res.1 == super::wheel_math::slot_for_level_spec(deadline_ticks, res.0 as int),
        deadline_ticks > self.current_tick
          ==> super::wheel_math::pos_for_level_spec(deadline_ticks, res.0 as int)
            > super::wheel_math::pos_for_level_spec(self.current_tick, res.0 as int),
        deadline_ticks == self.current_tick ==> res.0 == 0,
        res.0 < LEVELS - 1
          ==> super::wheel_math::pos_for_level_spec(deadline_ticks, res.0 as int) as int
            <= super::wheel_math::pos_for_level_spec(self.current_tick, res.0 as int) as int
              + (if res.0 == 0 { (LEVEL_SIZE - 1) as int } else { LEVEL_SIZE as int }),
        res.0 == 0 ==> deadline_ticks - self.current_tick < LEVEL_SIZE as u64,
    )
  )]
  #[inline]
  fn place(&self, deadline_ticks: u64) -> (usize, usize) {
    #[cfg(not(verus_keep_ghost))]
    assert!(
      deadline_ticks >= self.current_tick,
      "clock: placing a deadline {deadline_ticks} before tick {}",
      self.current_tick
    );
    super::wheel_math::place_slot(self.current_tick, deadline_ticks)
  }

  #[allow(clippy::option_if_let_else, clippy::too_many_lines)]
  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
      requires
        self.wf(),
      ensures
        ret.is_some() <==> (exists|id: TimerId| #[trigger] self.is_active_spec(id)),
        ret matches Some(d) ==> (
          d >= self.current_tick_spec()
            && (self.current_tick_spec() < u64::MAX ==> d > self.current_tick_spec())
            && (forall|id: TimerId| #[trigger] self.is_active_spec(id)
              ==> d <= self@[id])
        ),
    )
  )]
  pub(crate) fn earliest_active_deadline(&self) -> Option<u64> {
    let mut earliest: Option<u64> = None;
    let mut level = 0usize;
    #[cfg_attr(
      verus_keep_ghost,
      verus_spec(
        invariant
          self.wf(),
          level <= LEVELS - 1,
          earliest.is_some() <==> (exists|l: int, s: usize|
            0 <= l < level as int && s < LEVEL_SIZE
              && #[trigger] self.levels[l].is_marked_spec(s)),
          earliest matches Some(e) ==> (
            e >= self.current_tick
              && (self.current_tick < u64::MAX ==> e > self.current_tick)
              && (forall|i: int|
                0 <= i < self.timers@.len()
                  && #[trigger] self.timers@[i].entry.pending_index == ACTIVE_TIMER
                  && (self.timers@[i].level as int) < level as int
                ==> e <= self.timers@[i].entry.deadline_ticks)
          ),
        decreases LEVELS - 1 - level,
      )
    )]
    while level < LEVELS - 1 {
      #[cfg(verus_keep_ghost)]
      let prev_earliest = earliest;
      let start = (super::wheel_math::slot_for_level(self.current_tick, level)
        + 1)
        % LEVEL_SIZE;
      let found = self.levels[level].first_from(start);
      if let Some(slot) = found {
        let tick = self.levels[level].earliest[slot];
        #[cfg(verus_keep_ghost)]
        proof! {
          reveal(all_slots_earliest_wf);
          assert(self.levels[level as int].heads[slot as int] != NIL);
          if self.current_tick < u64::MAX {
            super::wheel_math::lemma_pos_gt_implies_deadline_gt(
              tick,
              self.current_tick,
              level as int,
            );
          }
        }
        earliest = match earliest {
          Some(known) if known <= tick => Some(known),
          _ => Some(tick),
        };
      }
      #[cfg(verus_keep_ghost)]
      proof! {
        match found {
          Some(slot) => {
            assert(self.levels[level as int].is_marked_spec(slot));
            let e = earliest.unwrap();
            assert(e <= self.levels[level as int].earliest[slot as int]);
            match prev_earliest {
              Some(e0) => {
                assert(e <= e0);
              }
              None => {
                assert forall|i: int|
                  0 <= i < self.timers@.len()
                    && #[trigger] self.timers@[i].entry.pending_index == ACTIVE_TIMER
                    && (self.timers@[i].level as int) < level as int
                  implies false
                by {
                  let tm = self.timers@[i];
                  let li = tm.level as int;
                  let si = tm.slot as usize;
                  assert(self.slot_list_at(li, si as int).contains(i as u32));
                  assert(slot_list_wf(self.levels, self.timers@, self.slot_lists@, li, si as int, Set::empty()));
                  assert(self.levels[li].is_marked_spec(si)) by {
                    reveal(slot_list_wf);
                  };
                };
              }
            }
            assert forall|i: int|
              0 <= i < self.timers@.len()
                && #[trigger] self.timers@[i].entry.pending_index == ACTIVE_TIMER
                && (self.timers@[i].level as int) == level as int
              implies e <= self.timers@[i].entry.deadline_ticks
            by {
              reveal(all_timers_within_turn);
              let tm = self.timers@[i];
              let si = tm.slot as usize;
              assert(self.slot_list_at(level as int, si as int).contains(i as u32));
              assert(slot_list_wf(self.levels, self.timers@, self.slot_lists@, level as int, si as int, Set::empty()));
              assert(self.levels[level as int].is_marked_spec(si)) by {
                reveal(slot_list_wf);
              };
              assert(slot_list_wf(self.levels, self.timers@, self.slot_lists@, level as int, slot as int, Set::empty()));
              let list_slot = self.slot_list_at(level as int, slot as int);
              assert(list_slot.len() > 0) by {
                reveal(slot_list_wf);
              };
              let a0 = list_slot[0] as int;
              assert(0 <= a0 < self.timers@.len()
                && self.timers@[a0].entry.pending_index == ACTIVE_TIMER
                && self.timers@[a0].level as int == level as int
                && self.timers@[a0].slot as usize == slot
                && self.levels[level as int].earliest[slot as int] <= self.timers@[a0].entry.deadline_ticks) by {
                reveal(slot_list_wf);
                assert(slot_elem(list_slot, 0) == list_slot[0]);
              };
              if self.current_tick < u64::MAX {
                super::wheel_math::lemma_circular_dist_eq_pos_diff(
                  self.current_tick,
                  self.timers@[a0].entry.deadline_ticks,
                  level as int,
                );
                super::wheel_math::lemma_circular_dist_eq_pos_diff(
                  self.current_tick,
                  tm.entry.deadline_ticks,
                  level as int,
                );
                let pa = super::wheel_math::pos_for_level_spec(self.timers@[a0].entry.deadline_ticks, level as int);
                let pi = super::wheel_math::pos_for_level_spec(tm.entry.deadline_ticks, level as int);
                assert(pa <= pi);
                if pa < pi {
                  super::wheel_math::lemma_pos_gt_implies_deadline_gt(
                    tm.entry.deadline_ticks,
                    self.timers@[a0].entry.deadline_ticks,
                    level as int,
                  );
                } else {
                  assert(si == slot);
                  let k = choose|k: int| 0 <= k < list_slot.len() && list_slot[k] == i as u32;
                  assert(self.levels[level as int].earliest[slot as int] <= tm.entry.deadline_ticks) by {
                    reveal(slot_list_wf);
                    assert(slot_elem(list_slot, k) == list_slot[k]);
                  };
                }
              }
            };
          }
          None => {
            assert forall|i: int|
              0 <= i < self.timers@.len()
                && #[trigger] self.timers@[i].entry.pending_index == ACTIVE_TIMER
                && (self.timers@[i].level as int) == level as int
              implies false
            by {
              let tm = self.timers@[i];
              let si = tm.slot as usize;
              assert(self.slot_list_at(level as int, si as int).contains(i as u32));
              assert(slot_list_wf(self.levels, self.timers@, self.slot_lists@, level as int, si as int, Set::empty()));
              assert(self.levels[level as int].is_marked_spec(si)) by {
                reveal(slot_list_wf);
              };
            };
          }
        }
      }
      level += 1;
    }
    let top = &self.levels[LEVELS - 1];
    let mut word = 0usize;
    #[cfg_attr(
      verus_keep_ghost,
      verus_spec(
        invariant
          self.wf(),
          top == &self.levels[LEVELS - 1],
          word <= LEVEL_WORDS,
          earliest.is_some() <==> (exists|l: int, s: usize|
            ((0 <= l < LEVELS - 1 && s < LEVEL_SIZE)
              || (l == LEVELS - 1 && s < word * 64))
              && #[trigger] self.levels[l].is_marked_spec(s)),
          earliest matches Some(e) ==> (
            e >= self.current_tick
              && (self.current_tick < u64::MAX ==> e > self.current_tick)
              && (forall|i: int|
                0 <= i < self.timers@.len()
                  && #[trigger] self.timers@[i].entry.pending_index == ACTIVE_TIMER
                  && ((self.timers@[i].level as int) < LEVELS - 1
                    || (self.timers@[i].slot as int) < (word * 64) as int)
                ==> e <= self.timers@[i].entry.deadline_ticks)
          ),
        decreases LEVEL_WORDS - word,
      )
    )]
    while word < LEVEL_WORDS {
      let mut bits = top.occupied[word];
      #[cfg_attr(
        verus_keep_ghost,
        verus_spec(
          invariant
            self.wf(),
            top == &self.levels[LEVELS - 1],
            word < LEVEL_WORDS,
            forall|b: usize| b < 64 && #[trigger] super::wheel_math::bit_is_set(bits, b)
              ==> super::wheel_math::bit_is_set(top.occupied[word as int], b),
            earliest.is_some() <==> (
              (exists|l: int, s: usize|
                ((0 <= l < LEVELS - 1 && s < LEVEL_SIZE)
                  || (l == LEVELS - 1 && s < word * 64))
                  && #[trigger] self.levels[l].is_marked_spec(s))
                || (exists|b: usize| b < 64
                  && #[trigger] super::wheel_math::bit_is_set(top.occupied[word as int], b)
                  && !super::wheel_math::bit_is_set(bits, b))
            ),
            earliest matches Some(e) ==> (
              e >= self.current_tick
                && (self.current_tick < u64::MAX ==> e > self.current_tick)
                && (forall|i: int|
                  0 <= i < self.timers@.len()
                    && #[trigger] self.timers@[i].entry.pending_index == ACTIVE_TIMER
                    && ((self.timers@[i].level as int) < LEVELS - 1
                      || (self.timers@[i].slot as int) < (word * 64) as int)
                  ==> e <= self.timers@[i].entry.deadline_ticks)
                && (forall|b: usize| b < 64
                  && #[trigger] super::wheel_math::bit_is_set(top.occupied[word as int], b)
                  && !super::wheel_math::bit_is_set(bits, b)
                  ==> e <= top.earliest[(word * 64 + b) as int])
            ),
          decreases bits,
        )
      )]
      while bits != 0 {
        #[cfg(verus_keep_ghost)]
        let prev_earliest = earliest;
        let bit = super::wheel_math::lowest_bit_index(bits);
        let slot = word * 64 + bit;
        let tick = top.earliest[slot];
        #[cfg(verus_keep_ghost)]
        proof! {
          reveal(all_slots_earliest_wf);
          assert(self.levels[LEVELS - 1].is_marked_spec(slot));
          assert(self.levels[LEVELS - 1].heads[slot as int] != NIL);
          if self.current_tick < u64::MAX {
            super::wheel_math::lemma_pos_gt_implies_deadline_gt(
              tick,
              self.current_tick,
              (LEVELS - 1) as int,
            );
          }
        }
        earliest = match earliest {
          Some(known) if known <= tick => Some(known),
          _ => Some(tick),
        };
        #[cfg(verus_keep_ghost)]
        proof! {
          super::wheel_math::lemma_clear_lowest_bit_exact(bits, bit);
          match prev_earliest {
            Some(e0) => {
              assert(earliest.unwrap() <= e0);
            }
            None => {
              assert forall|i: int|
                0 <= i < self.timers@.len()
                  && #[trigger] self.timers@[i].entry.pending_index == ACTIVE_TIMER
                  && ((self.timers@[i].level as int) < LEVELS - 1
                    || (self.timers@[i].slot as int) < (word * 64) as int)
                implies false
              by {
                let tm = self.timers@[i];
                let li = tm.level as int;
                let si = tm.slot as usize;
                assert(self.slot_list_at(li, si as int).contains(i as u32));
                assert(slot_list_wf(self.levels, self.timers@, self.slot_lists@, li, si as int, Set::empty()));
                assert(self.levels[li].is_marked_spec(si)) by {
                  reveal(slot_list_wf);
                };
              };
            }
          }
          assert(earliest.unwrap() <= top.earliest[(word * 64 + bit) as int]);
        }
        bits &= bits - 1;
      }
      #[cfg(verus_keep_ghost)]
      proof! {
        super::wheel_math::lemma_zero_word_clears_all(bits);
        assert((exists|b: usize| b < 64
          && #[trigger] super::wheel_math::bit_is_set(top.occupied[word as int], b)
          && !super::wheel_math::bit_is_set(bits, b))
          <==> (exists|s: usize| word * 64 <= s < (word + 1) * 64
            && #[trigger] self.levels[LEVELS - 1].is_marked_spec(s))) by {
          if exists|b: usize| b < 64 && super::wheel_math::bit_is_set(top.occupied[word as int], b) {
            let b = choose|b: usize| b < 64 && super::wheel_math::bit_is_set(top.occupied[word as int], b);
            let s = (word * 64 + b) as usize;
            assert(s / 64 == word && s % 64 == b);
            assert(self.levels[LEVELS - 1].is_marked_spec(s));
          }
          if exists|s: usize| word * 64 <= s < (word + 1) * 64 && #[trigger] self.levels[LEVELS - 1].is_marked_spec(s) {
            let s = choose|s: usize| word * 64 <= s < (word + 1) * 64 && #[trigger] self.levels[LEVELS - 1].is_marked_spec(s);
            let b = (s - word * 64) as usize;
            assert(s / 64 == word && s % 64 == b);
            assert(super::wheel_math::bit_is_set(top.occupied[word as int], b));
          }
        };
        if earliest.is_some() {
          let e = earliest.unwrap();
          assert forall|i: int|
            0 <= i < self.timers@.len()
              && #[trigger] self.timers@[i].entry.pending_index == ACTIVE_TIMER
              && (self.timers@[i].level as int) == LEVELS - 1
              && (word * 64) as int <= (self.timers@[i].slot as int)
              && (self.timers@[i].slot as int) < ((word + 1) * 64) as int
            implies e <= self.timers@[i].entry.deadline_ticks
          by {
            let s = self.timers@[i].slot as usize;
            let b = s - word * 64;
            assert(s / 64 == word && s % 64 == b);
            assert(self.slot_list_at(LEVELS - 1, s as int).contains(i as u32));
            assert(slot_list_wf(self.levels, self.timers@, self.slot_lists@, LEVELS - 1, s as int, Set::empty()));
            assert(self.levels[LEVELS - 1].is_marked_spec(s)) by {
              reveal(slot_list_wf);
            };
            let list_s = self.slot_list_at(LEVELS - 1, s as int);
            let k = choose|k: int| 0 <= k < list_s.len() && list_s[k] == i as u32;
            assert(top.earliest[s as int] <= self.timers@[i].entry.deadline_ticks) by {
              reveal(slot_list_wf);
              assert(slot_elem(list_s, k) == list_s[k]);
            };
          };
        }
      }
      word += 1;
    }
    #[cfg(verus_keep_ghost)]
    proof! {
      if earliest.is_some() {
        let (l, s) = choose|l: int, s: usize|
          0 <= l < LEVELS && s < LEVEL_SIZE && self.levels[l].is_marked_spec(s);
        assert(slot_list_wf(self.levels, self.timers@, self.slot_lists@, l, s as int, Set::empty()));
        let list_s = self.slot_list_at(l, s as int);
        assert(list_s.len() > 0) by {
          reveal(slot_list_wf);
        };
        let a0 = list_s[0] as int;
        assert(0 <= a0 < self.timers@.len() && self.timers@[a0].entry.pending_index == ACTIVE_TIMER) by {
          reveal(slot_list_wf);
          assert(slot_elem(list_s, 0) == list_s[0]);
        };
        assert(self.is_active_spec(self.timers@[a0].id));
      } else {
        assert forall|id: TimerId| !#[trigger] self.is_active_spec(id) by {
          if self.is_active_spec(id) {
            let i = (#[verifier::truncate] (id as u32)) as int;
            let l = self.timers@[i].level as int;
            let s = self.timers@[i].slot as usize;
            assert(self.slot_list_at(l, s as int).contains(i as u32));
            assert(slot_list_wf(self.levels, self.timers@, self.slot_lists@, l, s as int, Set::empty()));
            assert(self.levels[l].is_marked_spec(s)) by {
              reveal(slot_list_wf);
            };
          }
        };
      }
    }
    earliest
  }

  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
      ensures
        ret == self.has_expired_spec(),
    )
  )]
  #[inline]
  pub fn has_expired(&self) -> bool {
    self.pending_index < self.pending_fire.len()
  }

  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
      requires
        self.wf(),
      ensures
        ret == self@.dom().contains(id),
    )
  )]
  #[inline]
  pub fn contains(&self, id: TimerId) -> bool {
    let index = (id as u32) as usize;
    if index >= self.timers.len() {
      return false;
    }
    let slot = self.timers.at(index);
    slot.is_occupied() && slot.id == id
  }

  #[allow(clippy::cast_lossless)]
  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
      ensures
        ret >= 1,
        super::dur_total_nanos(duration) == 0 ==> ret == 1,
        super::dur_total_nanos(duration) > 0
          && super::dur_total_nanos(duration) <= (u64::MAX as nat) * 1_000_000nat ==> (
          (ret as nat) * 1_000_000nat >= super::dur_total_nanos(duration)
            && ((ret - 1) as nat) * 1_000_000nat < super::dur_total_nanos(duration)
        ),
        super::dur_total_nanos(duration) > (u64::MAX as nat) * 1_000_000nat ==> ret == u64::MAX,
    )
  )]
  #[inline]
  pub(crate) fn duration_to_ticks(duration: Duration) -> u64 {
    let subsec_nanos = duration.subsec_nanos();
    let subsec_ms =
      if subsec_nanos == 0 { 0u32 } else { (subsec_nanos - 1) / 1_000_000 + 1 };
    let ticks =
      duration.as_secs().saturating_mul(1_000).saturating_add(subsec_ms as u64);
    if ticks == 0 { 1 } else { ticks }
  }

  #[allow(clippy::option_if_let_else)]
  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
      requires
        self.wf(),
      ensures
        ret.is_some() <==> (exists|id: TimerId| #[trigger] self.is_active_spec(id)),
        ret matches Some(dur) ==> (
          (self.current_tick_spec() < u64::MAX ==> super::dur_total_nanos(dur) > 0)
            && (forall|id: TimerId| #[trigger] self.is_active_spec(id)
              ==> super::dur_total_nanos(dur) <= (if self@[id] > self.current_tick_spec() {
                (self@[id] - self.current_tick_spec()) as nat
              } else {
                0nat
              }) * 1_000_000nat)
        ),
    )
  )]
  pub fn next_deadline(&self) -> Option<Duration> {
    match self.earliest_active_deadline() {
      None => None,
      Some(deadline_ticks) => {
        if deadline_ticks <= self.current_tick {
          Some(Duration::from_millis(0))
        } else {
          Some(ticks_duration(deadline_ticks - self.current_tick))
        }
      }
    }
  }

  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
      requires
        level < LEVELS,
      ensures
        ret == (self.current_tick >> (LEVEL_BITS * level as u32)),
    )
  )]
  fn position(&self, level: usize) -> u64 {
    self.current_tick >> (LEVEL_BITS * level as u32)
  }

  #[cfg_attr(verus_keep_ghost, verifier::rlimit(20))]
  #[allow(
    clippy::manual_let_else,
    clippy::question_mark,
    clippy::option_if_let_else,
    clippy::manual_unwrap_or,
    clippy::too_many_lines
  )]
  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
      requires
        level < LEVELS,
        self.current_tick < u64::MAX,
      ensures
        match ret {
          Some((slot, at)) => slot < LEVEL_SIZE
            && at > self.current_tick
            && self.levels[level as int].is_marked_spec(slot)
            && (forall|deadline: u64, target: u64|
              super::wheel_math::pos_for_level_spec(deadline, level as int)
                > super::wheel_math::pos_for_level_spec(self.current_tick, level as int)
                && self.levels[level as int].is_marked_spec(
                  super::wheel_math::slot_for_level_spec(deadline, level as int)
                )
                && target < at
              ==> #[trigger] super::wheel_math::pos_for_level_spec(target, level as int)
                < #[trigger] super::wheel_math::pos_for_level_spec(deadline, level as int)),
          None => forall|s: usize| s < LEVEL_SIZE
            ==> !#[trigger] self.levels[level as int].is_marked_spec(s),
        },
    )
  )]
  fn next_slot(&self, level: usize) -> Option<(usize, u64)> {
    let position = self.position(level);
    let next_pos = position.wrapping_add(1);
    let start = (next_pos % (LEVEL_SIZE as u64)) as usize;
    let slot = match self.levels[level].first_from(start) {
      Some(s) => s,
      None => return None,
    };
    let ahead = (slot as u64).wrapping_sub(next_pos) % (LEVEL_SIZE as u64);
    let shift = LEVEL_BITS * level as u32;
    let at = match position.checked_add(ahead + 1) {
      Some(slots) => match slots.checked_mul(1u64 << shift) {
        Some(v) => {
          #[cfg(verus_keep_ghost)]
          proof! {
            super::wheel_math::lemma_shifted_step_gt_tick(
              self.current_tick,
              shift,
              ahead,
              slots,
              v,
            );
          }
          v
        }
        None => u64::MAX,
      },
      None => u64::MAX,
    };
    #[cfg(verus_keep_ghost)]
    proof! {
      assert(position < u64::MAX) by {
        let t = self.current_tick;
        if level == 0 {
          assert(t < u64::MAX ==> (t >> 0u32) < u64::MAX) by (bit_vector);
        } else if level == 1 {
          assert(t < u64::MAX ==> (t >> 8u32) < u64::MAX) by (bit_vector);
        } else if level == 2 {
          assert(t < u64::MAX ==> (t >> 16u32) < u64::MAX) by (bit_vector);
        } else {
          assert(t < u64::MAX ==> (t >> 24u32) < u64::MAX) by (bit_vector);
        }
      };
      assert(next_pos as int == position as int + 1);
      assert(ahead as int == ((slot as int - start as int + 256) % 256)) by {
        let sl = slot as u64;
        let np = next_pos;
        let st = (np % 256u64) as u64;
        assert(sl < 256u64 && st == np % 256u64
          ==> (sub(sl, np) % 256u64) as int == ((sl as int - st as int + 256) % 256)
        ) by (bit_vector);
      };
      assert((1u64 << shift) >= 1u64) by (bit_vector)
        requires shift == 0u32 || shift == 8u32 || shift == 16u32 || shift == 24u32;
      assert forall|deadline: u64, target: u64|
        super::wheel_math::pos_for_level_spec(deadline, level as int)
          > super::wheel_math::pos_for_level_spec(self.current_tick, level as int)
          && self.levels[level as int].is_marked_spec(
            super::wheel_math::slot_for_level_spec(deadline, level as int)
          )
          && target < at
        implies #[trigger] super::wheel_math::pos_for_level_spec(target, level as int)
          < #[trigger] super::wheel_math::pos_for_level_spec(deadline, level as int)
      by {
        let sd = super::wheel_math::slot_for_level_spec(deadline, level as int);
        assert(sd < LEVEL_SIZE) by {
          let pd = super::wheel_math::pos_for_level_spec(deadline, level as int);
          super::wheel_math::lemma_mask_lt_256(pd);
        };
        assert(ahead as int <= ((sd as int - start as int + 256) % 256));
        assert((target as int) < (position as int + 1 + ahead as int) * ((1u64 << shift) as int)) by (nonlinear_arith)
          requires
            (target as int) < (at as int),
            (at as int) <= u64::MAX as int,
            (1u64 << shift) as int >= 1,
            (at as int) == (position as int + 1 + ahead as int) * ((1u64 << shift) as int)
              || (position as int + 1 + ahead as int) > u64::MAX as int
              || (position as int + 1 + ahead as int) * ((1u64 << shift) as int) > u64::MAX as int;
        super::wheel_math::lemma_next_slot_le_deadline_bucket(
          self.current_tick,
          deadline,
          level as int,
          slot,
          ahead,
          target,
        );
      };
    }
    Some((slot, at))
  }

  #[allow(clippy::option_if_let_else, clippy::too_many_lines)]
  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
      requires
        self.current_tick < u64::MAX,
      ensures
        match ret {
          Some(t) => t > self.current_tick
            && (forall|l: int, deadline: u64, target: u64|
              0 <= l < LEVELS
                && super::wheel_math::pos_for_level_spec(deadline, l)
                  > super::wheel_math::pos_for_level_spec(self.current_tick, l)
                && self.levels[l].is_marked_spec(
                  super::wheel_math::slot_for_level_spec(deadline, l)
                )
                && target < t
              ==> #[trigger] super::wheel_math::pos_for_level_spec(target, l)
                < #[trigger] super::wheel_math::pos_for_level_spec(deadline, l)),
          None => forall|l: int, s: usize| 0 <= l < LEVELS && s < LEVEL_SIZE
            ==> !#[trigger] self.levels[l].is_marked_spec(s),
        },
    )
  )]
  fn next_busy_tick(&self) -> Option<u64> {
    let mut best: Option<u64> = None;
    let mut level = 0usize;
    #[cfg_attr(
      verus_keep_ghost,
      verus_spec(
        invariant
          level <= LEVELS,
          self.current_tick < u64::MAX,
          match best {
            Some(b) => b > self.current_tick
              && (forall|l: int, deadline: u64, target: u64|
                0 <= l < level as int
                  && super::wheel_math::pos_for_level_spec(deadline, l)
                    > super::wheel_math::pos_for_level_spec(self.current_tick, l)
                  && self.levels[l].is_marked_spec(
                    super::wheel_math::slot_for_level_spec(deadline, l)
                  )
                  && target < b
                ==> #[trigger] super::wheel_math::pos_for_level_spec(target, l)
                  < #[trigger] super::wheel_math::pos_for_level_spec(deadline, l)),
            None => forall|l: int, s: usize| 0 <= l < level as int && s < LEVEL_SIZE
              ==> !#[trigger] self.levels[l].is_marked_spec(s),
          },
        decreases LEVELS - level,
      )
    )]
    while level < LEVELS {
      #[cfg(verus_keep_ghost)]
      let prev_best = best;
      let cand = self.next_slot(level);
      if let Some((_, at)) = cand {
        best = match best {
          Some(b) if b <= at => Some(b),
          _ => Some(at),
        };
      }
      #[cfg(verus_keep_ghost)]
      proof! {
        match best {
          Some(b) => {
            assert forall|l: int, deadline: u64, target: u64|
              0 <= l < (level + 1) as int
                && super::wheel_math::pos_for_level_spec(deadline, l)
                  > super::wheel_math::pos_for_level_spec(self.current_tick, l)
                && self.levels[l].is_marked_spec(
                  super::wheel_math::slot_for_level_spec(deadline, l)
                )
                && target < b
              implies #[trigger] super::wheel_math::pos_for_level_spec(target, l)
                < #[trigger] super::wheel_math::pos_for_level_spec(deadline, l)
            by {
              let sd = super::wheel_math::slot_for_level_spec(deadline, l);
              super::wheel_math::lemma_mask_lt_256(super::wheel_math::pos_for_level_spec(deadline, l));
              if l < level as int {
                match prev_best {
                  Some(pb) => {
                    assert(b <= pb);
                    assert(target < pb);
                  }
                  None => {
                    assert(!self.levels[l].is_marked_spec(sd));
                  }
                }
              } else {
                match cand {
                  Some((_, at)) => {
                    assert(b <= at);
                    assert(target < at);
                  }
                  None => {
                    assert(!self.levels[level as int].is_marked_spec(sd));
                  }
                }
              }
            };
          }
          None => {}
        }
      }
      level += 1;
    }
    best
  }

  #[cfg_attr(verus_keep_ghost, verifier::rlimit(30))]
  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(
      requires
        old(self).wf(),
      ensures
        final(self).wf(),
        final(self).current_tick_spec() == old(self).current_tick_spec(),
        (id as u32) < u32::MAX - 1 ==> (
          final(self)@.dom().contains(id)
            && final(self).is_active_spec(id)
            && final(self)@[id] >= old(self).current_tick_spec()
            && (old(self).current_tick_spec() < u64::MAX
              ==> final(self)@[id] > old(self).current_tick_spec())
            && ((old(self).current_tick_spec() as nat) * 1_000_000nat + super::dur_total_nanos(duration)
              <= (u64::MAX as nat) * 1_000_000nat
              ==> (final(self)@[id] as nat) * 1_000_000nat
                >= (old(self).current_tick_spec() as nat) * 1_000_000nat + super::dur_total_nanos(duration))
            && (forall|other: TimerId| #[trigger] final(self)@.dom().contains(other) && other != id
              ==> (other as u32) != (id as u32)
                && old(self)@.dom().contains(other)
                && final(self)@[other] == old(self)@[other])
            && (forall|other: TimerId| #[trigger] old(self)@.dom().contains(other) && (other as u32) != (id as u32)
              ==> final(self)@.dom().contains(other)
                && final(self)@[other] == old(self)@[other])
            && (forall|other: TimerId| #[trigger] old(self).is_undelivered_spec(other) && (other as u32) != (id as u32)
              ==> final(self).is_undelivered_spec(other))
            && (forall|other: TimerId| #[trigger] final(self).is_undelivered_spec(other)
              ==> (other as u32) != (id as u32) && old(self).is_undelivered_spec(other))
        ),
        (id as u32) >= u32::MAX - 1 ==> (
          final(self)@ == old(self)@
            && (forall|other: TimerId| #[trigger] final(self).is_undelivered_spec(other)
              == old(self).is_undelivered_spec(other))
            && (forall|other: TimerId| #[trigger] final(self).is_active_spec(other)
              == old(self).is_active_spec(other))
        ),
    )
  )]
  #[inline]
  pub fn schedule(&mut self, id: TimerId, duration: Duration) {
    let deadline_ticks =
      self.current_tick.saturating_add(Self::duration_to_ticks(duration));
    self.schedule_at(id, deadline_ticks);
  }

  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
      requires
        old(self).wf(),
        required_len < u32::MAX as usize,
      ensures
        final(self).wf(),
        final(self)@ == old(self)@,
        final(self).current_tick == old(self).current_tick,
        final(self).pending_fire@ == old(self).pending_fire@,
        final(self).pending_index == old(self).pending_index,
        match ret {
          Ok(()) => final(self).timers@.len() >= required_len
            && final(self).timers@.len() >= old(self).timers@.len()
            && (forall|i: int| #![auto] 0 <= i < old(self).timers@.len()
              ==> final(self).timers@[i] == old(self).timers@[i])
            && (forall|i: int| #![auto] old(self).timers@.len() <= i < final(self).timers@.len()
              ==> final(self).timers@[i].entry.pending_index == EMPTY_TIMER),
          Err(_) => final(self).timers@ == old(self).timers@,
        },
    )
  )]
  #[cold]
  #[inline(never)]
  fn grow_timer_slots(
    &mut self,
    required_len: usize,
  ) -> Result<(), AllocError> {
    if required_len > self.timers.len() {
      self.timers.try_resize(required_len, TimerSlot::EMPTY)?;
      #[cfg(verus_keep_ghost)]
      proof! {
        lemma_count_occupied_extend_empty(
          old(self).timers@,
          self.timers@,
          self.timers@.len() as int,
        );
        assert forall|l: int, s: int|
          0 <= l < LEVELS && 0 <= s < LEVEL_SIZE
          implies #[trigger] slot_list_wf(self.levels, self.timers@, self.slot_lists@, l, s, Set::empty()) by {
          assert(slot_list_wf(old(self).levels, old(self).timers@, old(self).slot_lists@, l, s, Set::empty()));
          assert forall|k: int| 0 <= k < slot_list_get(old(self).slot_lists@, l, s).len() implies
            !Set::<u32>::empty().contains(#[trigger] slot_list_get(old(self).slot_lists@, l, s)[k])
              && self.timers@[slot_list_get(old(self).slot_lists@, l, s)[k] as int]
                == old(self).timers@[slot_list_get(old(self).slot_lists@, l, s)[k] as int]
          by {
            reveal(slot_list_wf);
            assert(slot_elem(slot_list_get(old(self).slot_lists@, l, s), k)
              == slot_list_get(old(self).slot_lists@, l, s)[k]);
          };
          lemma_slot_list_wf_frame(
            old(self).levels, old(self).timers@, old(self).slot_lists@,
            self.levels, self.timers@, self.slot_lists@,
            l, s, Set::empty(), Set::empty(),
          );
        };
        assert(all_timers_within_turn(self.timers@, self.current_tick, Set::empty())) by {
          reveal(all_timers_within_turn);
        };
        assert(pending_no_stale_wf(self.pending_has_stale, self.pending_index, self.pending_fire@, self.timers@)) by {
          reveal(pending_no_stale_wf);
        };
      }
    }
    Ok(())
  }

  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(
      requires
        old(self).wf(),
      ensures
        final(self).wf(),
        final(self)@ == old(self)@,
        final(self).current_tick_spec() == old(self).current_tick_spec().saturating_add(ticks),
        forall|id: TimerId| #[trigger] old(self).is_undelivered_spec(id)
          ==> final(self).is_undelivered_spec(id),
        forall|id: TimerId| #[trigger] final(self).is_undelivered_spec(id)
          ==> old(self).is_undelivered_spec(id) || old(self).is_active_spec(id),
        forall|id: TimerId| #[trigger] final(self).is_active_spec(id)
          ==> old(self).is_active_spec(id),
        forall|id: TimerId| #[trigger] old(self).is_active_spec(id)
          && !final(self).is_active_spec(id)
          ==> final(self).is_undelivered_spec(id),
        forall|id: TimerId| #[trigger] old(self).is_active_spec(id)
          && ((final(self).current_tick_spec() < u64::MAX
            && old(self)@[id] <= final(self).current_tick_spec())
            || old(self)@[id] < final(self).current_tick_spec())
          ==> final(self).is_undelivered_spec(id),
    )
  )]
  #[inline]
  pub fn advance_by(&mut self, ticks: u64) {
    self.advance_to(self.current_tick.saturating_add(ticks));
  }

  #[allow(clippy::too_many_lines)]
  #[cfg_attr(verus_keep_ghost, verifier::rlimit(110))]
  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
      requires
        old(self).wf_at(Set::empty(), placed_tick@, level as int),
        level < LEVELS,
        slot < LEVEL_SIZE,
        slot == super::wheel_math::slot_for_level_spec(old(self).current_tick, level as int),
        placed_tick@ == old(self).current_tick
          || (placed_tick@ < u64::MAX && old(self).current_tick == (placed_tick@ + 1) as u64),
      ensures
        final(self).wf_at(
          old(self).slot_list_at(level as int, slot as int).to_set(),
          placed_tick@,
          (level + 1) as int,
        ),
        final(self)@ == old(self)@,
        final(self).current_tick == old(self).current_tick,
        final(self).timers@ == old(self).timers@,
        final(self).pending_fire@ == old(self).pending_fire@,
        final(self).pending_index == old(self).pending_index,
        !final(self).levels[level as int].is_marked_spec(slot),
        final(self).slot_list_at(level as int, slot as int) == Seq::<u32>::empty(),
        seq_unique(old(self).slot_list_at(level as int, slot as int)),
        old(self).slot_list_at(level as int, slot as int).len() == 0 <==> ret == NIL,
        old(self).slot_list_at(level as int, slot as int).len() > 0
          ==> ret == old(self).slot_list_at(level as int, slot as int)[0],
        forall|k: int| 0 <= k < old(self).slot_list_at(level as int, slot as int).len() ==> (
          (#[trigger] old(self).slot_list_at(level as int, slot as int)[k] as int) < final(self).timers@.len()
            && final(self).timers@[old(self).slot_list_at(level as int, slot as int)[k] as int].entry.pending_index == ACTIVE_TIMER
            && final(self).timers@[old(self).slot_list_at(level as int, slot as int)[k] as int].next
              == old(self).slot_list_at(level as int, slot as int)[circ_next(k, old(self).slot_list_at(level as int, slot as int).len() as int)]
        ),
        ret == NIL || (ret as int) < final(self).timers@.len(),
    )
  )]
  fn take_slot(
    &mut self,
    level: usize,
    slot: usize,
    #[cfg(verus_keep_ghost)] placed_tick: Ghost<u64>,
  ) -> u32 {
    let head = self.levels[level].heads[slot];
    self.levels[level].heads[slot] = NIL;
    #[cfg(not(verus_keep_ghost))]
    assert_eq!(
      self.levels[level].is_marked(slot),
      head != NIL,
      "clock: level {level} slot {slot} is marked wrong"
    );
    self.levels[level].unmark(slot);
    #[cfg(verus_keep_ghost)]
    proof! {
      let old_list = old(self).slot_list_at(level as int, slot as int);
      let old_set = old_list.to_set();
      self.slot_lists = Ghost(self.slot_lists@.insert((level as int, slot as int), Seq::empty()));
      assert(slot_list_wf(old(self).levels, old(self).timers@, old(self).slot_lists@, level as int, slot as int, Set::empty()));
      assert(seq_unique(old_list)
        && (old_list.len() == 0 <==> head == NIL)
        && (old_list.len() > 0 ==> head == old_list[0])
        && (forall|k: int| 0 <= k < old_list.len() ==> (
          (#[trigger] old_list[k] as int) < self.timers@.len()
            && self.timers@[old_list[k] as int].entry.pending_index == ACTIVE_TIMER
            && self.timers@[old_list[k] as int].level as int == level as int
            && self.timers@[old_list[k] as int].slot as int == slot as int
            && self.timers@[old_list[k] as int].next == old_list[circ_next(k, old_list.len() as int)]
        ))) by {
        reveal(slot_list_wf);
        assert forall|k: int| 0 <= k < old_list.len() implies
          (#[trigger] old_list[k] as int) < self.timers@.len()
            && self.timers@[old_list[k] as int].entry.pending_index == ACTIVE_TIMER
            && self.timers@[old_list[k] as int].level as int == level as int
            && self.timers@[old_list[k] as int].slot as int == slot as int
            && self.timers@[old_list[k] as int].next == old_list[circ_next(k, old_list.len() as int)]
        by {
          assert(slot_elem(old_list, k) == old_list[k]);
        };
      };
      assert forall|l: int, s: int|
        0 <= l < LEVELS && 0 <= s < LEVEL_SIZE
        implies #[trigger] slot_list_wf(self.levels, self.timers@, self.slot_lists@, l, s, old_set) by {
        if l == level as int && s == slot as int {
          lemma_slot_list_wf_empty(self.levels, self.timers@, self.slot_lists@, l, s, old_set);
        } else {
          assert(slot_list_wf(old(self).levels, old(self).timers@, old(self).slot_lists@, l, s, Set::empty()));
          let other = slot_list_get(old(self).slot_lists@, l, s);
          assert forall|k: int| 0 <= k < other.len() implies !old_set.contains(#[trigger] other[k]) by {
            reveal(slot_list_wf);
            assert(slot_elem(other, k) == other[k]);
            if old_set.contains(other[k]) {
              let m = choose|m: int| 0 <= m < old_list.len() && old_list[m] == other[k];
              assert(slot_elem(old_list, m) == old_list[m]);
              assert(self.timers@[old_list[m] as int].level as int == level as int);
              assert(self.timers@[old_list[m] as int].slot as int == slot as int);
              assert(self.timers@[other[k] as int].level as int == l);
              assert(self.timers@[other[k] as int].slot as int == s);
            }
          };
          lemma_slot_list_wf_frame(
            old(self).levels, old(self).timers@, old(self).slot_lists@,
            self.levels, self.timers@, self.slot_lists@,
            l, s, Set::empty(), old_set,
          );
        }
      };
      assert forall|i: int|
        0 <= i < self.timers@.len()
          && #[trigger] self.timers@[i].entry.pending_index == ACTIVE_TIMER
          && !old_set.contains(i as u32)
        implies self.slot_list_at(self.timers@[i].level as int, self.timers@[i].slot as int).contains(i as u32)
          && timer_placed_for_tick(
            self.timers@[i],
            if (self.timers@[i].level as int) < (level + 1) as int {
              self.current_tick
            } else {
              placed_tick@
            },
          )
      by {
        let tm = self.timers@[i];
        assert(!(tm.level as int == level as int && tm.slot as usize == slot)) by {
          if tm.level as int == level as int && tm.slot as usize == slot {
            assert(old_list.contains(i as u32));
          }
        };
        assert(self.slot_list_at(tm.level as int, tm.slot as int) == old(self).slot_list_at(tm.level as int, tm.slot as int));
        if (tm.level as int) == (level as int) && placed_tick@ < u64::MAX && self.current_tick == (placed_tick@ + 1) as u64 {
          super::wheel_math::lemma_tick_pos_step(placed_tick@, level as int);
          let pd = super::wheel_math::pos_for_level_spec(tm.entry.deadline_ticks, level as int);
          let pt = super::wheel_math::pos_for_level_spec(self.current_tick, level as int);
          assert(pd != pt) by {
            if pd == pt {
              assert(super::wheel_math::slot_for_level_spec(tm.entry.deadline_ticks, level as int) == slot);
            }
          };
          assert(pd > pt);
          super::wheel_math::lemma_pos_gt_implies_deadline_gt(tm.entry.deadline_ticks, self.current_tick, level as int);
        }
      };
      assert(all_timers_within_turn(self.timers@, self.current_tick, old_set)) by {
        reveal(all_timers_within_turn);
      };
      assert(all_slots_earliest_wf(self.levels, self.current_tick, placed_tick@, (level + 1) as int)) by {
        reveal(all_slots_earliest_wf);
        assert forall|l: int, s: int|
          0 <= l < LEVELS && 0 <= s < LEVEL_SIZE && #[trigger] self.levels[l].heads[s] != NIL
          implies slot_earliest_for_tick(
            self.levels[l].earliest[s],
            l,
            s,
            if l < (level + 1) as int { self.current_tick } else { placed_tick@ },
          )
        by {
          assert(old(self).levels[l].heads[s] != NIL);
          if l == level as int && placed_tick@ < u64::MAX && self.current_tick == (placed_tick@ + 1) as u64 {
            assert(s != slot as int);
            super::wheel_math::lemma_tick_pos_step(placed_tick@, level as int);
            let e = self.levels[l].earliest[s];
            let pd = super::wheel_math::pos_for_level_spec(e, level as int);
            let pt = super::wheel_math::pos_for_level_spec(self.current_tick, level as int);
            assert(pd != pt) by {
              if pd == pt {
                assert(super::wheel_math::slot_for_level_spec(e, level as int) == slot);
              }
            };
            assert(pd > pt);
            super::wheel_math::lemma_pos_gt_implies_deadline_gt(e, self.current_tick, level as int);
          }
        };
      };
    }
    head
  }

  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(
      requires
        idx < old(self).timers@.len(),
      ensures
        final(self).timers@ == old(self).timers@.update(idx as int, val),
        final(self).levels == old(self).levels,
        final(self).current_tick == old(self).current_tick,
        final(self).timer_count == old(self).timer_count,
        final(self).pending_fire@ == old(self).pending_fire@,
        final(self).pending_index == old(self).pending_index,
        final(self).pending_has_stale == old(self).pending_has_stale,
        final(self)@ == old(self)@,
        final(self).slot_lists@ == old(self).slot_lists@,
        count_occupied(final(self).timers@, final(self).timers@.len() as int)
          + (if old(self).timers@[idx as int].entry.pending_index != EMPTY_TIMER { 1nat } else { 0nat })
          == count_occupied(old(self).timers@, old(self).timers@.len() as int)
            + (if val.entry.pending_index != EMPTY_TIMER { 1nat } else { 0nat }),
    )
  )]
  #[inline]
  fn set_timer(&mut self, idx: usize, val: TimerSlot) {
    self.timers.set(idx, val);
    #[cfg(verus_keep_ghost)]
    proof! {
      lemma_count_occupied_update(
        old(self).timers@,
        old(self).timers@.len() as int,
        idx as int,
        val,
      );
    }
  }

  #[cfg_attr(verus_keep_ghost, verifier::rlimit(40))]
  #[cfg_attr(verus_keep_ghost, verifier::rlimit(30))]
  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(
      requires
        old(self).wf_at(unlinked@, placed_tick@, processed_levels@),
        index < old(self).timers@.len(),
        old(self).timers@[index as int].entry.pending_index == ACTIVE_TIMER,
        old(self).timers@[index as int].entry.deadline_ticks == deadline_ticks,
        deadline_ticks >= old(self).current_tick,
        old(self).current_tick < u64::MAX ==> deadline_ticks > old(self).current_tick,
        placed_tick@ <= old(self).current_tick,
        placed_tick@ < old(self).current_tick ==> processed_levels@ >= 1,
        unlinked@.contains(index as u32),
      ensures
        final(self).wf_at(unlinked@.remove(index as u32), placed_tick@, processed_levels@),
        final(self)@ == old(self)@,
        final(self).timers@.len() == old(self).timers@.len(),
        final(self).current_tick == old(self).current_tick,
        final(self).pending_fire@ == old(self).pending_fire@,
        final(self).pending_index == old(self).pending_index,
        forall|i: int| #![auto] 0 <= i < old(self).timers@.len()
          && old(self).timers@[i].entry.pending_index != ACTIVE_TIMER
          ==> final(self).timers@[i] == old(self).timers@[i],
        forall|i: int| #![auto] 0 <= i < old(self).timers@.len()
          ==> (final(self).timers@[i].entry.pending_index == ACTIVE_TIMER)
            == (old(self).timers@[i].entry.pending_index == ACTIVE_TIMER),
        forall|i: int| #![auto] 0 <= i < old(self).timers@.len()
          ==> final(self).timers@[i].id == old(self).timers@[i].id,
        forall|u: u32| #![auto] unlinked@.remove(index as u32).contains(u) && (u as int) < old(self).timers@.len()
          ==> final(self).timers@[u as int] == old(self).timers@[u as int],
    )
  )]
  #[allow(clippy::too_many_lines)]
  #[inline]
  fn link(
    &mut self,
    index: usize,
    deadline_ticks: u64,
    #[cfg(verus_keep_ghost)] unlinked: Ghost<Set<u32>>,
    #[cfg(verus_keep_ghost)] placed_tick: Ghost<u64>,
    #[cfg(verus_keep_ghost)] processed_levels: Ghost<int>,
  ) {
    let (level, slot) = self.place(deadline_ticks);
    #[cfg(not(verus_keep_ghost))]
    assert_eq!(self.timers.at(index).entry.pending_index, ACTIVE_TIMER);
    let head = self.levels[level].heads[slot];
    let this = index as u32;
    let (prev, next) = if head == NIL {
      #[cfg(not(verus_keep_ghost))]
      assert!(
        !self.levels[level].is_marked(slot),
        "clock: empty slot {slot} is marked"
      );
      self.levels[level].heads[slot] = this;
      self.levels[level].earliest[slot] = deadline_ticks;
      self.levels[level].mark(slot);
      (this, this)
    } else {
      #[cfg(not(verus_keep_ghost))]
      assert!(
        self.levels[level].is_marked(slot),
        "clock: busy slot {slot} is not marked"
      );
      let head_idx = head as usize;
      let head_slot = *self.timers.at(head_idx);
      let tail = head_slot.prev;
      let tail_idx = tail as usize;
      let mut tail_slot = *self.timers.at(tail_idx);
      tail_slot.next = this;
      self.set_timer(tail_idx, tail_slot);
      let mut head_slot = *self.timers.at(head_idx);
      head_slot.prev = this;
      self.set_timer(head_idx, head_slot);
      let cur_earliest = self.levels[level].earliest[slot];
      if deadline_ticks < cur_earliest {
        self.levels[level].earliest[slot] = deadline_ticks;
      }
      (tail, head)
    };
    let mut timer = *self.timers.at(index);
    timer.prev = prev;
    timer.next = next;
    timer.level = level as u8;
    timer.slot = slot as u8;
    self.set_timer(index, timer);
    #[cfg(verus_keep_ghost)]
    proof! {
      let old_list = old(self).slot_list_at(level as int, slot as int);
      let new_list = old_list.push(this);
      let next_unlinked = unlinked@.remove(this);
      self.slot_lists = Ghost(self.slot_lists@.insert((level as int, slot as int), new_list));
      assert(slot_list_wf(old(self).levels, old(self).timers@, old(self).slot_lists@, level as int, slot as int, unlinked@));
      if head != NIL {
        assert(head != this && prev != this) by {
          reveal(slot_list_wf);
          assert(slot_elem(old_list, 0) == old_list[0]);
          assert(slot_elem(old_list, old_list.len() - 1) == old_list[old_list.len() - 1]);
          assert(!unlinked@.contains(old_list[0]));
          assert(!unlinked@.contains(old_list[old_list.len() - 1]));
        };
      }
      lemma_link_target_slot_wf(
        old(self).levels, old(self).timers@, old(self).slot_lists@,
        self.levels, self.timers@, self.slot_lists@,
        level as int, slot as int, this, head, prev, deadline_ticks, unlinked@,
      );
      assert forall|l: int, s: int|
        0 <= l < LEVELS && 0 <= s < LEVEL_SIZE
        implies #[trigger] slot_list_wf(self.levels, self.timers@, self.slot_lists@, l, s, next_unlinked) by {
        if !(l == level as int && s == slot as int) {
          assert(slot_list_wf(old(self).levels, old(self).timers@, old(self).slot_lists@, l, s, unlinked@));
          let cur_list = slot_list_get(old(self).slot_lists@, l, s);
          assert forall|k: int| 0 <= k < cur_list.len() implies
            !next_unlinked.contains(#[trigger] cur_list[k])
              && self.timers@[cur_list[k] as int] == old(self).timers@[cur_list[k] as int]
          by {
            reveal(slot_list_wf);
            assert(slot_elem(cur_list, k) == cur_list[k]);
            assert(cur_list[k] != this);
            assert(!unlinked@.contains(cur_list[k]));
            if head != NIL {
              assert(slot_elem(old_list, 0) == head);
              assert(slot_elem(old_list, old_list.len() - 1) == prev);
              assert(cur_list[k] != head) by {
                if cur_list[k] == head {
                  assert(old(self).timers@[head as int].level as int == level as int);
                  assert(old(self).timers@[head as int].slot as int == slot as int);
                }
              };
              assert(cur_list[k] != prev) by {
                if cur_list[k] == prev {
                  assert(old(self).timers@[prev as int].level as int == level as int);
                  assert(old(self).timers@[prev as int].slot as int == slot as int);
                }
              };
            }
          };
          lemma_slot_list_wf_frame(
            old(self).levels, old(self).timers@, old(self).slot_lists@,
            self.levels, self.timers@, self.slot_lists@,
            l, s, unlinked@, next_unlinked,
          );
        }
      };
      assert forall|i: int|
        0 <= i < self.timers@.len()
          && #[trigger] self.timers@[i].entry.pending_index == ACTIVE_TIMER
          && !next_unlinked.contains(i as u32)
        implies self.slot_list_at(self.timers@[i].level as int, self.timers@[i].slot as int).contains(i as u32)
          && timer_placed_for_tick(
            self.timers@[i],
            if (self.timers@[i].level as int) < processed_levels@ {
              self.current_tick
            } else {
              placed_tick@
            },
          )
      by {
        reveal(all_timers_within_turn);
        if i == index as int {
          assert(new_list[old_list.len() as int] == this);
          if placed_tick@ < self.current_tick {
            let pt = placed_tick@;
            let ct = self.current_tick;
            assert(super::wheel_math::pos_for_level_spec(pt, level as int)
              <= super::wheel_math::pos_for_level_spec(ct, level as int)) by {
              if level == 0 {
                assert(pt <= ct ==> (pt >> 0u32) <= (ct >> 0u32)) by (bit_vector);
              } else if level == 1 {
                assert(pt <= ct ==> (pt >> 8u32) <= (ct >> 8u32)) by (bit_vector);
              } else if level == 2 {
                assert(pt <= ct ==> (pt >> 16u32) <= (ct >> 16u32)) by (bit_vector);
              } else {
                assert(pt <= ct ==> (pt >> 24u32) <= (ct >> 24u32)) by (bit_vector);
              }
            };
          }
        } else {
          assert(!unlinked@.contains(i as u32));
          let il = self.timers@[i].level as int;
          let islot = self.timers@[i].slot as int;
          if il == level as int && islot == slot as int {
            assert(old_list.contains(i as u32));
            let k = choose|k: int| 0 <= k < old_list.len() && old_list[k] == i as u32;
            assert(new_list[k] == i as u32);
          }
        }
      };
      assert(all_timers_within_turn(self.timers@, self.current_tick, next_unlinked)) by {
        reveal(all_timers_within_turn);
      };
      assert(all_slots_earliest_wf(self.levels, self.current_tick, placed_tick@, processed_levels@)) by {
        reveal(all_slots_earliest_wf);
        if placed_tick@ < self.current_tick {
          super::wheel_math::lemma_pos_mono(placed_tick@, self.current_tick, level as int);
        }
      };
      assert(pending_no_stale_wf(self.pending_has_stale, self.pending_index, self.pending_fire@, self.timers@)) by {
        reveal(pending_no_stale_wf);
        reveal(slot_list_wf);
        if head != NIL {
          assert(slot_elem(old_list, 0) == head);
          assert(slot_elem(old_list, old_list.len() - 1) == prev);
        }
      };
      assert forall|i: int| #![auto] 0 <= i < old(self).timers@.len()
        && old(self).timers@[i].entry.pending_index != ACTIVE_TIMER
        implies self.timers@[i] == old(self).timers@[i] by {
        reveal(slot_list_wf);
        assert(i != index as int);
        if head != NIL {
          assert(slot_elem(old_list, 0) == head);
          assert(slot_elem(old_list, old_list.len() - 1) == prev);
          assert(i != head as int);
          assert(i != prev as int);
        }
      };
      assert forall|u: u32| #![auto] next_unlinked.contains(u) && (u as int) < old(self).timers@.len()
        implies self.timers@[u as int] == old(self).timers@[u as int] by {
        reveal(slot_list_wf);
        assert(u != this);
        if head != NIL {
          assert(slot_elem(old_list, 0) == head);
          assert(slot_elem(old_list, old_list.len() - 1) == prev);
          assert(u != head) by {
            if u == head {
              assert(unlinked@.contains(old_list[0]));
            }
          };
          assert(u != prev) by {
            if u == prev {
              assert(unlinked@.contains(old_list[old_list.len() - 1]));
            }
          };
        }
      };
    }
  }

  #[cfg_attr(verus_keep_ghost, verifier::rlimit(30))]
  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(
      requires
        old(self).wf(),
        index < old(self).timers@.len(),
        old(self).timers@[index as int].entry.pending_index == ACTIVE_TIMER,
      ensures
        final(self).wf_except(Set::<u32>::empty().insert(index as u32)),
        final(self)@ == old(self)@,
        final(self).timers@.len() == old(self).timers@.len(),
        final(self).current_tick == old(self).current_tick,
        final(self).timer_count == old(self).timer_count,
        final(self).pending_fire@ == old(self).pending_fire@,
        final(self).pending_index == old(self).pending_index,
        final(self).timers@[index as int] == old(self).timers@[index as int],
        forall|i: int| #![auto] 0 <= i < old(self).timers@.len()
          && old(self).timers@[i].entry.pending_index != ACTIVE_TIMER
          ==> final(self).timers@[i] == old(self).timers@[i],
        forall|i: int| #![auto] 0 <= i < old(self).timers@.len()
          ==> (final(self).timers@[i].entry.pending_index == ACTIVE_TIMER)
            == (old(self).timers@[i].entry.pending_index == ACTIVE_TIMER),
    )
  )]
  #[allow(clippy::too_many_lines)]
  #[inline]
  fn unlink(&mut self, index: usize) {
    let cur = *self.timers.at(index);
    #[cfg(not(verus_keep_ghost))]
    assert_eq!(cur.entry.pending_index, ACTIVE_TIMER);
    let level = cur.level as usize;
    let slot = cur.slot as usize;
    #[cfg(not(verus_keep_ghost))]
    assert!(
      self.levels[level].is_marked(slot),
      "clock: a timer's slot is not marked"
    );
    #[cfg(verus_keep_ghost)]
    let old_list_g = snapshot_slot_list(self, level, slot);
    if cur.next == index as u32 {
      #[cfg(not(verus_keep_ghost))]
      assert_eq!(cur.prev, cur.next, "clock: a lone timer's links disagree");
      self.levels[level].heads[slot] = NIL;
      self.levels[level].unmark(slot);
      #[cfg(verus_keep_ghost)]
      proof! {
        let old_list = old_list_g@;
        assert(old_list.contains(index as u32));
        let pos = choose|k: int| 0 <= k < old_list.len() && old_list[k] == index as u32;
        let u_one = Set::<u32>::empty().insert(index as u32);
        assert(slot_list_wf(old(self).levels, old(self).timers@, old(self).slot_lists@, level as int, slot as int, Set::empty()));
        assert(old_list.len() == 1) by {
          reveal(slot_list_wf);
          assert(slot_elem(old_list, pos) == index as u32);
          if old_list.len() > 1 {
            let nxt = circ_next(pos, old_list.len() as int);
            assert(nxt != pos);
            lemma_seq_unique_neq(old_list, nxt, pos);
            assert(old_list[nxt] == cur.next);
            assert(old_list[nxt] == old_list[pos]);
          }
        };
        self.slot_lists = Ghost(self.slot_lists@.insert((level as int, slot as int), Seq::empty()));
        assert forall|l: int, s: int|
          0 <= l < LEVELS && 0 <= s < LEVEL_SIZE
          implies #[trigger] slot_list_wf(self.levels, self.timers@, self.slot_lists@, l, s, u_one) by {
          if l == level as int && s == slot as int {
            lemma_slot_list_wf_empty(self.levels, self.timers@, self.slot_lists@, l, s, u_one);
          } else {
            assert(slot_list_wf(old(self).levels, old(self).timers@, old(self).slot_lists@, l, s, Set::empty()));
            let cur_list = slot_list_get(old(self).slot_lists@, l, s);
            assert forall|k: int| 0 <= k < cur_list.len() implies
              !u_one.contains(#[trigger] cur_list[k])
                && self.timers@[cur_list[k] as int] == old(self).timers@[cur_list[k] as int]
            by {
              reveal(slot_list_wf);
              assert(slot_elem(cur_list, k) == cur_list[k]);
              assert(cur_list[k] != index as u32) by {
                if cur_list[k] == index as u32 {
                  assert(old(self).timers@[index as int].level as int == level as int);
                  assert(old(self).timers@[index as int].slot as int == slot as int);
                }
              };
            };
            lemma_slot_list_wf_frame(
              old(self).levels, old(self).timers@, old(self).slot_lists@,
              self.levels, self.timers@, self.slot_lists@,
              l, s, Set::empty(), u_one,
            );
          }
        };
        assert forall|i: int|
          0 <= i < self.timers@.len()
            && #[trigger] self.timers@[i].entry.pending_index == ACTIVE_TIMER
            && !u_one.contains(i as u32)
          implies self.slot_list_at(self.timers@[i].level as int, self.timers@[i].slot as int).contains(i as u32)
        by {
          assert(i != index as int);
          let il = self.timers@[i].level as int;
          let islot = self.timers@[i].slot as int;
          if il == level as int && islot == slot as int {
            assert(old_list.contains(i as u32));
            let ok = choose|k: int| 0 <= k < old_list.len() && old_list[k] == i as u32;
            assert(ok == 0);
            assert(old_list[0] == index as u32);
          }
        };
        assert(all_timers_within_turn(self.timers@, self.current_tick, u_one)) by {
          reveal(all_timers_within_turn);
        };
        assert(all_slots_earliest_wf(self.levels, self.current_tick, self.current_tick, LEVELS as int)) by {
          reveal(all_slots_earliest_wf);
        };
      }
    } else {
      #[cfg(not(verus_keep_ghost))]
      assert_ne!(
        cur.prev, index as u32,
        "clock: a timer with company links back"
      );
      let prev_idx = cur.prev as usize;
      let next_idx = cur.next as usize;
      let mut prev_slot = *self.timers.at(prev_idx);
      prev_slot.next = cur.next;
      self.set_timer(prev_idx, prev_slot);
      let mut next_slot = *self.timers.at(next_idx);
      next_slot.prev = cur.prev;
      self.set_timer(next_idx, next_slot);
      if self.levels[level].heads[slot] == index as u32 {
        self.levels[level].heads[slot] = cur.next;
      }
      #[cfg(verus_keep_ghost)]
      proof! {
        let old_list = old_list_g@;
        assert(old_list.contains(index as u32));
        let pos = choose|k: int| 0 <= k < old_list.len() && old_list[k] == index as u32;
        let u_one = Set::<u32>::empty().insert(index as u32);
        assert(slot_list_wf(old(self).levels, old(self).timers@, old(self).slot_lists@, level as int, slot as int, Set::empty()));
        assert(old_list.len() >= 2) by {
          reveal(slot_list_wf);
          assert(slot_elem(old_list, pos) == index as u32);
          if old_list.len() == 1 {
            assert(cur.next == old_list[0]);
            assert(cur.next == index as u32);
          }
        };
        let new_list = old_list.subrange(0, pos).add(old_list.subrange(pos + 1, old_list.len() as int));
        self.slot_lists = Ghost(self.slot_lists@.insert((level as int, slot as int), new_list));
        lemma_unlink_target_slot_wf(
          old(self).levels, old(self).timers@, old(self).slot_lists@,
          self.levels, self.timers@, self.slot_lists@,
          level as int, slot as int, index as u32, pos,
        );
        assert forall|l: int, s: int|
          0 <= l < LEVELS && 0 <= s < LEVEL_SIZE
          implies #[trigger] slot_list_wf(self.levels, self.timers@, self.slot_lists@, l, s, u_one) by {
          if !(l == level as int && s == slot as int) {
            assert(slot_list_wf(old(self).levels, old(self).timers@, old(self).slot_lists@, l, s, Set::empty()));
            let cur_list = slot_list_get(old(self).slot_lists@, l, s);
            assert forall|k: int| 0 <= k < cur_list.len() implies
              !u_one.contains(#[trigger] cur_list[k])
                && self.timers@[cur_list[k] as int] == old(self).timers@[cur_list[k] as int]
            by {
              reveal(slot_list_wf);
              assert(slot_elem(cur_list, k) == cur_list[k]);
              assert(slot_elem(old_list, pos) == index as u32);
              assert(slot_elem(old_list, circ_prev(pos, old_list.len() as int)) == cur.prev);
              assert(slot_elem(old_list, circ_next(pos, old_list.len() as int)) == cur.next);
              assert(cur_list[k] != index as u32);
              assert(cur_list[k] != cur.prev) by {
                if cur_list[k] == cur.prev {
                  assert(old(self).timers@[cur.prev as int].level as int == level as int);
                  assert(old(self).timers@[cur.prev as int].slot as int == slot as int);
                }
              };
              assert(cur_list[k] != cur.next) by {
                if cur_list[k] == cur.next {
                  assert(old(self).timers@[cur.next as int].level as int == level as int);
                  assert(old(self).timers@[cur.next as int].slot as int == slot as int);
                }
              };
            };
            lemma_slot_list_wf_frame(
              old(self).levels, old(self).timers@, old(self).slot_lists@,
              self.levels, self.timers@, self.slot_lists@,
              l, s, Set::empty(), u_one,
            );
          }
        };
        assert forall|i: int|
          0 <= i < self.timers@.len()
            && #[trigger] self.timers@[i].entry.pending_index == ACTIVE_TIMER
            && !u_one.contains(i as u32)
          implies self.slot_list_at(self.timers@[i].level as int, self.timers@[i].slot as int).contains(i as u32)
        by {
          assert(i != index as int);
          let il = self.timers@[i].level as int;
          let islot = self.timers@[i].slot as int;
          if il == level as int && islot == slot as int {
            assert(old_list.contains(i as u32));
            let ok = choose|k: int| 0 <= k < old_list.len() && old_list[k] == i as u32;
            assert(ok != pos);
            if ok < pos {
              assert(new_list[ok] == i as u32);
            } else {
              assert(new_list[ok - 1] == i as u32);
            }
          }
        };
        assert(all_timers_within_turn(self.timers@, self.current_tick, u_one)) by {
          reveal(all_timers_within_turn);
        };
        assert(all_slots_earliest_wf(self.levels, self.current_tick, self.current_tick, LEVELS as int)) by {
          reveal(all_slots_earliest_wf);
        };
        assert forall|i: int| #![auto] 0 <= i < old(self).timers@.len()
          && old(self).timers@[i].entry.pending_index != ACTIVE_TIMER
          implies self.timers@[i] == old(self).timers@[i] by {
          reveal(slot_list_wf);
          assert(slot_elem(old_list, pos) == index as u32);
          assert(slot_elem(old_list, circ_prev(pos, old_list.len() as int)) == cur.prev);
          assert(slot_elem(old_list, circ_next(pos, old_list.len() as int)) == cur.next);
          assert(i != cur.prev as int);
          assert(i != cur.next as int);
        };
        assert(pending_no_stale_wf(self.pending_has_stale, self.pending_index, self.pending_fire@, self.timers@)) by {
          reveal(pending_no_stale_wf);
        };
      }
    }
  }

  #[cfg_attr(verus_keep_ghost, verifier::rlimit(30))]
  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(
      requires
        old(self).wf(),
      ensures
        final(self).wf(),
        final(self).current_tick_spec() == old(self).current_tick_spec(),
        (id as u32) < u32::MAX - 1 ==> (
          final(self)@.dom().contains(id)
            && final(self).is_active_spec(id)
            && final(self)@[id] == (if deadline_ticks < old(self).current_tick_spec().saturating_add(1) {
              old(self).current_tick_spec().saturating_add(1)
            } else {
              deadline_ticks
            })
            && (forall|other: TimerId| #[trigger] final(self)@.dom().contains(other) && other != id
              ==> (other as u32) != (id as u32)
                && old(self)@.dom().contains(other)
                && final(self)@[other] == old(self)@[other])
            && (forall|other: TimerId| #[trigger] old(self)@.dom().contains(other) && (other as u32) != (id as u32)
              ==> final(self)@.dom().contains(other)
                && final(self)@[other] == old(self)@[other])
            && (forall|other: TimerId| #[trigger] old(self).is_undelivered_spec(other) && (other as u32) != (id as u32)
              ==> final(self).is_undelivered_spec(other))
            && (forall|other: TimerId| #[trigger] final(self).is_undelivered_spec(other)
              ==> (other as u32) != (id as u32) && old(self).is_undelivered_spec(other))
        ),
        (id as u32) >= u32::MAX - 1 ==> (
          final(self)@ == old(self)@
            && (forall|other: TimerId| #[trigger] final(self).is_undelivered_spec(other)
              == old(self).is_undelivered_spec(other))
            && (forall|other: TimerId| #[trigger] final(self).is_active_spec(other)
              == old(self).is_active_spec(other))
        ),
    )
  )]
  #[allow(clippy::too_many_lines)]
  #[inline]
  pub(crate) fn schedule_at(&mut self, id: TimerId, deadline_ticks: u64) {
    let min_deadline = self.current_tick.saturating_add(1);
    let deadline_ticks =
      if deadline_ticks < min_deadline { min_deadline } else { deadline_ticks };

    let index = id as u32 as usize;
    if index >= self.timers.len() {
      if index >= (u32::MAX - 1) as usize {
        return;
      }
      if self.grow_timer_slots(index + 1).is_err() {
        crate::verus_vec::oom_abort::<TimerSlot>();
      }
    }
    let previous = *self.timers.at(index);
    if !previous.is_occupied() {
      #[cfg(verus_keep_ghost)]
      proof! {
        lemma_count_occupied_lt_when_empty(
          self.timers@,
          self.timers@.len() as int,
          index as int,
        );
      }
      self.timer_count += 1;
      #[cfg(not(verus_keep_ghost))]
      assert!(
        self.timer_count <= self.timers.len(),
        "clock: {} timers tracked in a table of {}",
        self.timer_count,
        self.timers.len()
      );
    } else if previous.entry.pending_index == ACTIVE_TIMER {
      self.unlink(index);
    } else if self
      .pending_is_undelivered(previous.id, previous.entry.pending_index)
    {
      self.pending_has_stale = true;
    }
    #[cfg(verus_keep_ghost)]
    let pre_set = snapshot_timers(self);
    let mut timer = *self.timers.at(index);
    timer.id = id;
    timer.entry = TimerEntry { deadline_ticks, pending_index: ACTIVE_TIMER };
    timer.prev = index as u32;
    timer.next = index as u32;
    timer.level = 0;
    timer.slot = 0;
    self.set_timer(index, timer);
    #[cfg(verus_keep_ghost)]
    let unlinked_one = ghost_singleton_set(index as u32);
    #[cfg(verus_keep_ghost)]
    proof! {
      let _ = pre_set;
      if previous.entry.pending_index != EMPTY_TIMER {
        let removed = self.model@.remove(previous.id);
        assert(!removed.dom().contains(id)) by {
          if removed.dom().contains(id) {
            assert(self.model@.dom().contains(id));
            assert(previous.id == id);
          }
        };
        assert(removed.dom().len() == self.model@.dom().len() - 1);
        self.model = Ghost(removed.insert(id, deadline_ticks));
        assert(self.model@.dom().len() == old(self).model@.dom().len());
      } else {
        assert(!self.model@.dom().contains(id));
        self.model = Ghost(self.model@.insert(id, deadline_ticks));
        assert(self.model@.dom().len() == old(self).model@.dom().len() + 1);
      }
      assert forall|l: int, s: int|
        0 <= l < LEVELS && 0 <= s < LEVEL_SIZE
        implies #[trigger] slot_list_wf(self.levels, self.timers@, self.slot_lists@, l, s, unlinked_one@) by {
        let prev_u = if previous.entry.pending_index == ACTIVE_TIMER { Set::<u32>::empty().insert(index as u32) } else { Set::<u32>::empty() };
        assert(slot_list_wf(self.levels, pre_set@, self.slot_lists@, l, s, prev_u));
        let cur_list = slot_list_get(self.slot_lists@, l, s);
        assert forall|k: int| 0 <= k < cur_list.len() implies
          !unlinked_one@.contains(#[trigger] cur_list[k])
            && self.timers@[cur_list[k] as int] == pre_set@[cur_list[k] as int]
        by {
          reveal(slot_list_wf);
          assert(slot_elem(cur_list, k) == cur_list[k]);
          assert(cur_list[k] != index as u32) by {
            if cur_list[k] == index as u32 {
              if previous.entry.pending_index == ACTIVE_TIMER {
                assert(prev_u.contains(index as u32));
              } else {
                assert(pre_set@[index as int].entry.pending_index != ACTIVE_TIMER);
              }
            }
          };
        };
        lemma_slot_list_wf_frame(
          self.levels, pre_set@, self.slot_lists@,
          self.levels, self.timers@, self.slot_lists@,
          l, s, prev_u, unlinked_one@,
        );
      };
      assert forall|i: int|
        0 <= i < self.timers@.len()
          && #[trigger] self.timers@[i].entry.pending_index == ACTIVE_TIMER
          && !unlinked_one@.contains(i as u32)
        implies self.slot_list_at(self.timers@[i].level as int, self.timers@[i].slot as int).contains(i as u32)
      by {
        assert(i != index as int);
        let prev_u = if previous.entry.pending_index == ACTIVE_TIMER { Set::<u32>::empty().insert(index as u32) } else { Set::<u32>::empty() };
        assert(!prev_u.contains(i as u32));
      };
      assert(all_timers_within_turn(self.timers@, self.current_tick, unlinked_one@)) by {
        reveal(all_timers_within_turn);
      };
      assert(pending_no_stale_wf(self.pending_has_stale, self.pending_index, self.pending_fire@, self.timers@)) by {
        reveal(pending_no_stale_wf);
      };
    }
    #[cfg(verus_keep_ghost)]
    let cur_tick_g = ghost_u64(self.current_tick);
    #[cfg(verus_keep_ghost)]
    let all_levels_g = ghost_int(LEVELS);
    self.link(
      index,
      deadline_ticks,
      #[cfg(verus_keep_ghost)]
      unlinked_one,
      #[cfg(verus_keep_ghost)]
      cur_tick_g,
      #[cfg(verus_keep_ghost)]
      all_levels_g,
    );
    #[cfg(verus_keep_ghost)]
    proof! {
      assert(unlinked_one@.remove(index as u32) =~= Set::<u32>::empty());
    }
  }

  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
      requires
        old(self).wf(),
      ensures
        final(self).wf(),
        final(self).current_tick_spec() == old(self).current_tick_spec(),
        ret == old(self)@.dom().contains(id),
        final(self)@ =~= old(self)@.remove(id),
        !final(self).is_undelivered_spec(id),
        forall|other: TimerId| #[trigger] old(self).is_undelivered_spec(other) && other != id
          ==> final(self).is_undelivered_spec(other),
        forall|other: TimerId| #[trigger] final(self).is_undelivered_spec(other)
          ==> other != id && old(self).is_undelivered_spec(other),
    )
  )]
  pub fn remove(&mut self, id: TimerId) -> bool {
    if self.timer_count == 0 {
      return false;
    }
    let index = id as u32 as usize;
    if index >= self.timers.len() {
      return false;
    }
    let slot = *self.timers.at(index);
    if !slot.is_occupied() || slot.id != id {
      return false;
    }
    if slot.entry.pending_index == ACTIVE_TIMER {
      self.unlink(index);
    } else if self.pending_is_undelivered(slot.id, slot.entry.pending_index) {
      self.pending_has_stale = true;
    }
    #[cfg(verus_keep_ghost)]
    let pre_set = snapshot_timers(self);
    self.set_timer(index, TimerSlot::EMPTY);
    #[cfg(not(verus_keep_ghost))]
    assert!(self.timer_count > 0, "clock: removed timer {id}, none counted");
    self.timer_count -= 1;
    #[cfg(verus_keep_ghost)]
    proof! {
      self.model = Ghost(self.model@.remove(id));
      let prev_u = if slot.entry.pending_index == ACTIVE_TIMER { Set::<u32>::empty().insert(index as u32) } else { Set::<u32>::empty() };
      assert forall|l: int, s: int|
        0 <= l < LEVELS && 0 <= s < LEVEL_SIZE
        implies #[trigger] slot_list_wf(self.levels, self.timers@, self.slot_lists@, l, s, Set::empty()) by {
        assert(slot_list_wf(self.levels, pre_set@, self.slot_lists@, l, s, prev_u));
        let cur_list = slot_list_get(self.slot_lists@, l, s);
        assert forall|k: int| 0 <= k < cur_list.len() implies
          !Set::<u32>::empty().contains(#[trigger] cur_list[k])
            && self.timers@[cur_list[k] as int] == pre_set@[cur_list[k] as int]
        by {
          reveal(slot_list_wf);
          assert(slot_elem(cur_list, k) == cur_list[k]);
          assert(cur_list[k] != index as u32) by {
            if cur_list[k] == index as u32 {
              if slot.entry.pending_index == ACTIVE_TIMER {
                assert(prev_u.contains(index as u32));
              } else {
                assert(pre_set@[index as int].entry.pending_index != ACTIVE_TIMER);
              }
            }
          };
        };
        lemma_slot_list_wf_frame(
          self.levels, pre_set@, self.slot_lists@,
          self.levels, self.timers@, self.slot_lists@,
          l, s, prev_u, Set::empty(),
        );
      };
      assert(all_timers_within_turn(self.timers@, self.current_tick, Set::empty())) by {
        reveal(all_timers_within_turn);
      };
      assert(pending_no_stale_wf(self.pending_has_stale, self.pending_index, self.pending_fire@, self.timers@)) by {
        reveal(pending_no_stale_wf);
      };
    }
    true
  }

  #[cfg_attr(verus_keep_ghost, verifier::rlimit(120))]
  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(
      requires
        old(self).wf_at(Set::empty(), placed_tick@, level as int),
        level < LEVELS,
        slot < LEVEL_SIZE,
        slot == super::wheel_math::slot_for_level_spec(old(self).current_tick, level as int),
        placed_tick@ == old(self).current_tick
          || (placed_tick@ < u64::MAX && old(self).current_tick == (placed_tick@ + 1) as u64),
      ensures
        final(self).wf_at(Set::empty(), placed_tick@, (level + 1) as int),
        final(self)@ == old(self)@,
        final(self).current_tick == old(self).current_tick,
        forall|id: TimerId| #[trigger] old(self).is_undelivered_spec(id)
          ==> final(self).is_undelivered_spec(id),
        forall|id: TimerId| #[trigger] final(self).is_undelivered_spec(id)
          ==> old(self).is_undelivered_spec(id) || old(self).is_active_spec(id),
        forall|id: TimerId| #[trigger] final(self).is_active_spec(id)
          ==> old(self).is_active_spec(id),
        forall|id: TimerId| #[trigger] old(self).is_active_spec(id)
          && !final(self).is_active_spec(id)
          ==> final(self).is_undelivered_spec(id),
    )
  )]
  #[allow(clippy::too_many_lines)]
  fn process_slot(
    &mut self,
    level: usize,
    slot: usize,
    #[cfg(verus_keep_ghost)] placed_tick: Ghost<u64>,
  ) {
    #[cfg(verus_keep_ghost)]
    let old_list_g = snapshot_slot_list(self, level, slot);
    let head = self.take_slot(
      level,
      slot,
      #[cfg(verus_keep_ghost)]
      placed_tick,
    );
    if head == NIL {
      #[cfg(verus_keep_ghost)]
      proof! {
        assert(old_list_g@.to_set() =~= Set::<u32>::empty());
      }
      return;
    }
    #[cfg(verus_keep_ghost)]
    let after_take_timers = snapshot_timers(self);
    #[cfg(verus_keep_ghost)]
    let next_level_g = ghost_int(level + 1);
    #[cfg(verus_keep_ghost)]
    proof! {
      lemma_no_dup_bounded_len(old_list_g@, self.timers@.len() as nat);
      assert(old_list_g@.subrange(0, old_list_g@.len() as int) =~= old_list_g@);
      assert(slot_list_wf(old(self).levels, old(self).timers@, old(self).slot_lists@, level as int, slot as int, Set::empty()));
      assert forall|j: int| #![auto] 0 <= j < old_list_g@.len() implies
        after_take_timers@[old_list_g@[j] as int].level as int == level as int
          && after_take_timers@[old_list_g@[j] as int].slot as usize == slot
          && slot == super::wheel_math::slot_for_level_spec(after_take_timers@[old_list_g@[j] as int].entry.deadline_ticks, level as int)
          && (level == 0 ==> (after_take_timers@[old_list_g@[j] as int].entry.deadline_ticks as int)
            <= (self.current_tick as int) + (LEVEL_SIZE - 1) as int)
      by {
        reveal(slot_list_wf);
        reveal(all_timers_within_turn);
        assert(slot_elem(old_list_g@, j) == old_list_g@[j]);
        let ti = old_list_g@[j] as int;
        assert(old(self).timers@[ti] == after_take_timers@[ti]);
        assert(old(self).timers@[ti].entry.pending_index == ACTIVE_TIMER);
        if level == 0 {
          let d = after_take_timers@[ti].entry.deadline_ticks;
          let ct = self.current_tick;
          assert((d >> 0u32) == d && (ct >> 0u32) == ct) by (bit_vector);
        }
      };
    }
    #[cfg(not(verus_keep_ghost))]
    assert!(!self.levels[level].is_marked(slot));
    let mut at = head;
    let mut remaining = self.timers.len();
    let mut done = false;
    #[cfg_attr(
      verus_keep_ghost,
      verus_spec(
        invariant
          level < LEVELS,
          slot < LEVEL_SIZE,
          slot == super::wheel_math::slot_for_level_spec(self.current_tick, level as int),
          next_level_g@ == (level + 1) as int,
          placed_tick@ <= self.current_tick,
          seq_unique(old_list_g@),
          old_list_g@.len() > 0,
          old_list_g@.len() <= self.timers@.len(),
          old_list_g@[0] == head,
          self@ == old(self)@,
          self.current_tick == old(self).current_tick,
          forall|id: TimerId| #[trigger] old(self).is_undelivered_spec(id)
            ==> self.is_undelivered_spec(id),
          forall|id: TimerId| #[trigger] self.is_undelivered_spec(id)
            ==> old(self).is_undelivered_spec(id) || old(self).is_active_spec(id),
          forall|id: TimerId| #[trigger] self.is_active_spec(id)
            ==> old(self).is_active_spec(id),
          forall|id: TimerId| #[trigger] old(self).is_active_spec(id)
            && !self.is_active_spec(id)
            ==> self.is_undelivered_spec(id),
          self.timers@.len() == after_take_timers@.len(),
          after_take_timers@ == old(self).timers@,
          forall|j: int| #![auto] 0 <= j < old_list_g@.len() ==> (
            after_take_timers@[old_list_g@[j] as int].level as int == level as int
              && after_take_timers@[old_list_g@[j] as int].slot as usize == slot
              && slot == super::wheel_math::slot_for_level_spec(after_take_timers@[old_list_g@[j] as int].entry.deadline_ticks, level as int)
              && (level == 0 ==> (after_take_timers@[old_list_g@[j] as int].entry.deadline_ticks as int)
                <= (self.current_tick as int) + (LEVEL_SIZE - 1) as int)
          ),
          remaining <= self.timers@.len(),
          !done ==> (
            (self.timers@.len() - remaining) < old_list_g@.len()
              && (at as int) < self.timers@.len()
              && at == old_list_g@[(self.timers@.len() - remaining) as int]
              && self.wf_at(
                old_list_g@.subrange((self.timers@.len() - remaining) as int, old_list_g@.len() as int).to_set(),
                placed_tick@,
                (level + 1) as int,
              )
              && (forall|j: int|
                (self.timers@.len() - remaining) <= j < old_list_g@.len()
                  ==> (#[trigger] old_list_g@[j] as int) < self.timers@.len()
                    && self.timers@[old_list_g@[j] as int] == after_take_timers@[old_list_g@[j] as int]
                    && self.timers@[old_list_g@[j] as int].entry.pending_index == ACTIVE_TIMER
                    && self.timers@[old_list_g@[j] as int].next == old_list_g@[circ_next(j, old_list_g@.len() as int)])
          ),
          done ==> self.wf_at(Set::empty(), placed_tick@, (level + 1) as int),
        decreases remaining,
      )
    )]
    while !done && remaining > 0 {
      #[cfg(verus_keep_ghost)]
      let cur_k = self.timers.len() - remaining;
      let idx = at as usize;
      let mut timer = *self.timers.at(idx);
      let next = timer.next;
      #[cfg(verus_keep_ghost)]
      proof! {
        assert(next == old_list_g@[circ_next(cur_k as int, old_list_g@.len() as int)]);
        lemma_subrange_to_set_remove_head(old_list_g@, cur_k as int);
      }
      let deadline = timer.entry.deadline_ticks;
      if timer.entry.pending_index == ACTIVE_TIMER {
        if deadline <= self.current_tick {
          let p_idx = self.pending_fire.len();
          if p_idx >= EMPTY_TIMER {
            crate::verus_vec::oom_abort::<TimerId>();
          }
          #[cfg(verus_keep_ghost)]
          let pre_clock = snapshot_clock(self);
          #[cfg(verus_keep_ghost)]
          let pre_set = snapshot_timers(self);
          timer.entry.pending_index = p_idx;
          self.set_timer(idx, timer);
          self.pending_fire.push(timer.id);
          #[cfg(verus_keep_ghost)]
          proof! {
            let prev_u = old_list_g@.subrange(cur_k as int, old_list_g@.len() as int).to_set();
            let tail = old_list_g@.subrange((cur_k + 1) as int, old_list_g@.len() as int).to_set();
            assert(tail =~= prev_u.remove(idx as u32));
            lemma_fire_preserves_slot_lists(
              self.levels,
              pre_set@,
              self.timers@,
              self.slot_lists@,
              idx as u32,
              prev_u,
              tail,
            );
            assert forall|i: int|
              0 <= i < self.timers@.len()
                && #[trigger] self.timers@[i].entry.pending_index == ACTIVE_TIMER
                && !tail.contains(i as u32)
              implies self.slot_list_at(self.timers@[i].level as int, self.timers@[i].slot as int).contains(i as u32)
                && timer_placed_for_tick(
                  self.timers@[i],
                  if (self.timers@[i].level as int) < (level + 1) as int {
                    self.current_tick
                  } else {
                    placed_tick@
                  },
                )
            by {
              assert(i != idx as int);
              assert(!prev_u.contains(i as u32));
            };
            assert forall|j: int| #![auto]
              (cur_k as int) + 1 <= j < old_list_g@.len()
              implies self.timers@[old_list_g@[j] as int] == after_take_timers@[old_list_g@[j] as int]
            by {
              lemma_seq_unique_neq(old_list_g@, j, cur_k as int);
              assert(old_list_g@[j] != idx as u32);
            };
            assert(all_timers_within_turn(self.timers@, self.current_tick, tail)) by {
              reveal(all_timers_within_turn);
            };
            assert(pending_no_stale_wf(self.pending_has_stale, self.pending_index, self.pending_fire@, self.timers@)) by {
              reveal(pending_no_stale_wf);
            };
            assert(self.is_undelivered_spec(timer.id));
            assert(old(self).timers@[idx as int] == pre_set@[idx as int]);
            assert(old(self).is_active_spec(timer.id));
            assert forall|other: TimerId| #[trigger] old(self).is_undelivered_spec(other)
              implies self.is_undelivered_spec(other) by {
              assert((other as u32) as int != idx as int);
            };
            assert forall|other: TimerId| #[trigger] self.is_undelivered_spec(other)
              implies old(self).is_undelivered_spec(other) || old(self).is_active_spec(other) by {
              if other != timer.id {
                assert((other as u32) as int != idx as int);
                assert(pre_clock@.is_undelivered_spec(other));
              }
            };
            assert forall|other: TimerId| #[trigger] self.is_active_spec(other)
              implies old(self).is_active_spec(other) by {
              assert((other as u32) as int != idx as int);
              assert(pre_clock@.is_active_spec(other));
            };
          }
        } else {
          #[cfg(verus_keep_ghost)]
          proof! {
            if level == 0 {
              let d = timer.entry.deadline_ticks;
              let ct = self.current_tick;
              assert(after_take_timers@[old_list_g@[cur_k as int] as int] == timer);
              assert((d >> 0u32) == d && (ct >> 0u32) == ct) by (bit_vector);
              super::wheel_math::lemma_mask_lt_256(d);
              super::wheel_math::lemma_mask_lt_256(ct);
              assert((d & 255u64) == (ct & 255u64));
              assert((ct < d && d - ct < 256u64 && (d & 255u64) == (ct & 255u64)) ==> false) by (bit_vector);
            }
          }
          assert!(level != 0, "clock: timer {} in level 0 not due", timer.id);
          #[cfg(verus_keep_ghost)]
          let pre_clock = snapshot_clock(self);
          #[cfg(verus_keep_ghost)]
          let pre_link = snapshot_timers(self);
          #[cfg(verus_keep_ghost)]
          let rem_unlinked = ghost_tail_set(old_list_g, cur_k);
          self.link(
            idx,
            deadline,
            #[cfg(verus_keep_ghost)]
            rem_unlinked,
            #[cfg(verus_keep_ghost)]
            placed_tick,
            #[cfg(verus_keep_ghost)]
            next_level_g,
          );
          #[cfg(verus_keep_ghost)]
          proof! {
            assert(rem_unlinked@.remove(idx as u32) =~= old_list_g@.subrange((cur_k + 1) as int, old_list_g@.len() as int).to_set());
            assert forall|j: int| #![auto]
              (cur_k as int) + 1 <= j < old_list_g@.len()
              implies self.timers@[old_list_g@[j] as int] == after_take_timers@[old_list_g@[j] as int] by {
              assert((old_list_g@[j] as int) < pre_link@.len());
              assert(pre_link@[old_list_g@[j] as int] == after_take_timers@[old_list_g@[j] as int]);
              let sub = old_list_g@.subrange((cur_k + 1) as int, old_list_g@.len() as int);
              assert(sub[j - (cur_k as int + 1)] == old_list_g@[j]);
              assert(rem_unlinked@.remove(idx as u32).contains(old_list_g@[j]));
            };
            assert forall|other: TimerId| #[trigger] self.is_undelivered_spec(other)
              implies old(self).is_undelivered_spec(other) || old(self).is_active_spec(other) by {
              assert(pre_clock@.is_undelivered_spec(other));
            };
            assert forall|other: TimerId| #[trigger] self.is_active_spec(other)
              implies old(self).is_active_spec(other) by {
              assert(pre_clock@.is_active_spec(other));
            };
          }
        }
      }
      if next == head || (next as usize) >= self.timers.len() {
        #[cfg(verus_keep_ghost)]
        proof! {
          assert((cur_k as int) + 1 == old_list_g@.len()) by {
            if (cur_k as int) + 1 < old_list_g@.len() {
              assert(next == old_list_g@[(cur_k as int) + 1]);
              lemma_seq_unique_neq(old_list_g@, (cur_k as int) + 1, 0);
              assert(old_list_g@[(cur_k as int) + 1] != old_list_g@[0]);
            }
          };
          assert(old_list_g@.subrange((cur_k + 1) as int, old_list_g@.len() as int).to_set() =~= Set::<u32>::empty());
        }
        done = true;
      } else {
        #[cfg(verus_keep_ghost)]
        proof! {
          assert((cur_k as int) + 1 < old_list_g@.len()) by {
            if (cur_k as int) + 1 == old_list_g@.len() {
              assert(next == head);
            }
          };
          assert(next == old_list_g@[(cur_k as int) + 1]);
        }
        at = next;
      }
      remaining -= 1;
    }
    #[cfg(not(verus_keep_ghost))]
    assert!(done, "clock: a wheel slot lists more timers than exist");
  }

  #[allow(clippy::too_many_lines)]
  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(
      requires
        old(self).wf(),
        old(self).current_tick < u64::MAX,
      ensures
        final(self).wf(),
        final(self)@ == old(self)@,
        final(self).current_tick == old(self).current_tick + 1,
        forall|id: TimerId| #[trigger] old(self).is_undelivered_spec(id)
          ==> final(self).is_undelivered_spec(id),
        forall|id: TimerId| #[trigger] final(self).is_undelivered_spec(id)
          ==> old(self).is_undelivered_spec(id) || old(self).is_active_spec(id),
        forall|id: TimerId| #[trigger] final(self).is_active_spec(id)
          ==> old(self).is_active_spec(id),
        forall|id: TimerId| #[trigger] old(self).is_active_spec(id)
          && !final(self).is_active_spec(id)
          ==> final(self).is_undelivered_spec(id),
    )
  )]
  fn tick(&mut self) {
    #[cfg(not(verus_keep_ghost))]
    assert!(self.current_tick < u64::MAX, "clock: ticked past the last tick");
    #[cfg(verus_keep_ghost)]
    let old_tick_g = ghost_u64(self.current_tick);
    self.current_tick += 1;

    let slot0 = (self.current_tick % (LEVEL_SIZE as u64)) as usize;
    #[cfg(verus_keep_ghost)]
    proof! {
      let ct = self.current_tick;
      assert((ct % 256u64) == ((ct >> 0u32) & 0xFFu64)) by (bit_vector);
      assert forall|l: int| 0 <= l < LEVELS implies
        super::wheel_math::pos_for_level_spec(old_tick_g@, l)
          <= super::wheel_math::pos_for_level_spec(ct, l) by {
        super::wheel_math::lemma_pos_mono(old_tick_g@, ct, l);
      };
      assert(all_timers_within_turn(self.timers@, ct, Set::empty())) by {
        reveal(all_timers_within_turn);
      };
      assert(all_slots_earliest_wf(self.levels, ct, old_tick_g@, 0)) by {
        reveal(all_slots_earliest_wf);
      };
      assert forall|id: TimerId| #[trigger] old(self).is_undelivered_spec(id)
        implies self.is_undelivered_spec(id) by {};
      assert forall|id: TimerId| #[trigger] old(self).is_active_spec(id)
        implies self.is_active_spec(id) by {};
    }
    self.process_slot(
      0,
      slot0,
      #[cfg(verus_keep_ghost)]
      old_tick_g,
    );
    let mut level = 1usize;
    #[cfg_attr(
      verus_keep_ghost,
      verus_spec(
        invariant
          self.wf_at(Set::empty(), old_tick_g@, level as int),
          self@ == old(self)@,
          forall|id: TimerId| #[trigger] old(self).is_undelivered_spec(id)
            ==> self.is_undelivered_spec(id),
          forall|id: TimerId| #[trigger] self.is_undelivered_spec(id)
            ==> old(self).is_undelivered_spec(id) || old(self).is_active_spec(id),
          forall|id: TimerId| #[trigger] self.is_active_spec(id)
            ==> old(self).is_active_spec(id),
          forall|id: TimerId| #[trigger] old(self).is_active_spec(id)
            && !self.is_active_spec(id)
            ==> self.is_undelivered_spec(id),
          1 <= level <= LEVELS,
          old_tick_g@ == old(self).current_tick,
          old_tick_g@ < u64::MAX,
          self.current_tick == (old_tick_g@ + 1) as u64,
        decreases LEVELS - level,
      )
    )]
    while level < LEVELS {
      let lower = (self.position(level - 1) % (LEVEL_SIZE as u64)) as usize;
      if lower != 0 {
        #[cfg(verus_keep_ghost)]
        proof! {
          let p_lo = super::wheel_math::pos_for_level_spec(self.current_tick, (level - 1) as int);
          assert((p_lo % 256u64) == (p_lo & 0xFFu64)) by (bit_vector);
          assert(super::wheel_math::slot_for_level_spec(self.current_tick, (level - 1) as int) != 0);
          assert forall|i: int|
            0 <= i < self.timers@.len()
              && #[trigger] self.timers@[i].entry.pending_index == ACTIVE_TIMER
            implies timer_placed_for_tick(self.timers@[i], self.current_tick)
          by {
            let tm = self.timers@[i];
            if (tm.level as int) >= (level as int) {
              super::wheel_math::lemma_tick_pos_step(old_tick_g@, tm.level as int);
              assert(super::wheel_math::pos_for_level_spec(self.current_tick, tm.level as int)
                == super::wheel_math::pos_for_level_spec(old_tick_g@, tm.level as int));
              super::wheel_math::lemma_pos_gt_implies_deadline_gt(
                tm.entry.deadline_ticks,
                self.current_tick,
                tm.level as int,
              );
            }
          };
          assert(all_slots_earliest_wf(self.levels, self.current_tick, self.current_tick, LEVELS as int)) by {
            reveal(all_slots_earliest_wf);
            assert forall|l: int, s: int|
              0 <= l < LEVELS && 0 <= s < LEVEL_SIZE && #[trigger] self.levels[l].heads[s] != NIL
              implies slot_earliest_for_tick(self.levels[l].earliest[s], l, s, self.current_tick)
            by {
              if l >= level as int {
                super::wheel_math::lemma_tick_pos_step(old_tick_g@, l);
                super::wheel_math::lemma_pos_gt_implies_deadline_gt(
                  self.levels[l].earliest[s],
                  self.current_tick,
                  l,
                );
              }
            };
          };
        }
        return;
      }
      let slot = (self.position(level) % (LEVEL_SIZE as u64)) as usize;
      #[cfg(verus_keep_ghost)]
      proof! {
        let p_lv = super::wheel_math::pos_for_level_spec(self.current_tick, level as int);
        assert((p_lv % 256u64) == (p_lv & 0xFFu64)) by (bit_vector);
      }
      self.process_slot(
        level,
        slot,
        #[cfg(verus_keep_ghost)]
        old_tick_g,
      );
      level += 1;
    }
    #[cfg(verus_keep_ghost)]
    proof! {
      assert(all_slots_earliest_wf(self.levels, self.current_tick, self.current_tick, LEVELS as int)) by {
        reveal(all_slots_earliest_wf);
      };
    }
  }

  #[allow(
    clippy::manual_let_else,
    clippy::single_match_else,
    clippy::manual_assert,
    clippy::too_many_lines
  )]
  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(
      requires
        old(self).wf(),
      ensures
        final(self).wf(),
        final(self)@ == old(self)@,
        final(self).current_tick_spec() == if now_ticks > old(self).current_tick_spec() {
          now_ticks
        } else {
          old(self).current_tick_spec()
        },
        forall|id: TimerId| #[trigger] old(self).is_undelivered_spec(id)
          ==> final(self).is_undelivered_spec(id),
        forall|id: TimerId| #[trigger] final(self).is_undelivered_spec(id)
          ==> old(self).is_undelivered_spec(id) || old(self).is_active_spec(id),
        forall|id: TimerId| #[trigger] final(self).is_active_spec(id)
          ==> old(self).is_active_spec(id),
        forall|id: TimerId| #[trigger] old(self).is_active_spec(id)
          && !final(self).is_active_spec(id)
          ==> final(self).is_undelivered_spec(id),
        forall|id: TimerId| #[trigger] old(self).is_active_spec(id)
          && ((final(self).current_tick_spec() < u64::MAX
            && old(self)@[id] <= final(self).current_tick_spec())
            || old(self)@[id] < final(self).current_tick_spec())
          ==> final(self).is_undelivered_spec(id),
    )
  )]
  #[inline]
  pub fn advance_to(&mut self, now_ticks: u64) {
    if self.current_tick.checked_add(1) == Some(now_ticks) {
      self.tick();
      return;
    }
    #[cfg_attr(
      verus_keep_ghost,
      verus_spec(
        invariant
          self.wf(),
          self@ == old(self)@,
          forall|id: TimerId| #[trigger] old(self).is_undelivered_spec(id)
            ==> self.is_undelivered_spec(id),
          forall|id: TimerId| #[trigger] self.is_undelivered_spec(id)
            ==> old(self).is_undelivered_spec(id) || old(self).is_active_spec(id),
          forall|id: TimerId| #[trigger] self.is_active_spec(id)
            ==> old(self).is_active_spec(id),
          forall|id: TimerId| #[trigger] old(self).is_active_spec(id)
            && !self.is_active_spec(id)
            ==> self.is_undelivered_spec(id),
          self.current_tick >= old(self).current_tick,
          now_ticks > old(self).current_tick ==> self.current_tick <= now_ticks,
          now_ticks <= old(self).current_tick ==> self.current_tick == old(self).current_tick,
        decreases if now_ticks > self.current_tick {
          now_ticks - self.current_tick
        } else {
          0
        },
      )
    )]
    while self.current_tick < now_ticks {
      let next = match self.next_busy_tick() {
        Some(t) => t,
        None => {
          #[cfg(verus_keep_ghost)]
          proof! {
            assert forall|i: int|
              0 <= i < self.timers@.len()
                && #[trigger] self.timers@[i].entry.pending_index == ACTIVE_TIMER
              implies false
            by {
              let tm = self.timers@[i];
              let l = tm.level as int;
              let s = tm.slot as usize;
              assert(self.slot_list_at(l, s as int).contains(i as u32));
              assert(slot_list_wf(self.levels, self.timers@, self.slot_lists@, l, s as int, Set::empty()));
              reveal(slot_list_wf);
              assert(self.levels[l].heads[s as int] != NIL);
              assert(self.levels[l].is_marked_spec(s));
            };
            assert(all_timers_within_turn(self.timers@, now_ticks, Set::empty())) by {
              reveal(all_timers_within_turn);
            };
            assert(all_slots_earliest_wf(self.levels, now_ticks, now_ticks, LEVELS as int)) by {
              reveal(all_slots_earliest_wf);
            };
          }
          #[cfg(verus_keep_ghost)]
          let pre_clock = snapshot_clock(self);
          self.current_tick = now_ticks;
          #[cfg(verus_keep_ghost)]
          proof! {
            assert forall|id: TimerId| #[trigger] self.is_undelivered_spec(id)
              implies old(self).is_undelivered_spec(id) || old(self).is_active_spec(id) by {
              assert(pre_clock@.is_undelivered_spec(id));
            };
            assert forall|id: TimerId| #[trigger] self.is_active_spec(id)
              implies old(self).is_active_spec(id) by {
              assert(pre_clock@.is_active_spec(id));
            };
          }
          return;
        }
      };
      if next > now_ticks {
        #[cfg(verus_keep_ghost)]
        proof! {
          assert forall|i: int|
            0 <= i < self.timers@.len()
              && #[trigger] self.timers@[i].entry.pending_index == ACTIVE_TIMER
            implies timer_placed_for_tick(self.timers@[i], now_ticks)
          by {
            let tm = self.timers@[i];
            let l = tm.level as int;
            let s = tm.slot as usize;
            assert(self.slot_list_at(l, s as int).contains(i as u32));
            assert(slot_list_wf(self.levels, self.timers@, self.slot_lists@, l, s as int, Set::empty()));
            assert(self.levels[l].heads[s as int] != NIL) by {
              reveal(slot_list_wf);
            };
            assert(self.levels[l].is_marked_spec(s));
            assert(super::wheel_math::pos_for_level_spec(now_ticks, l)
              < super::wheel_math::pos_for_level_spec(tm.entry.deadline_ticks, l));
            super::wheel_math::lemma_pos_gt_implies_deadline_gt(tm.entry.deadline_ticks, now_ticks, l);
            super::wheel_math::lemma_pos_mono(self.current_tick, now_ticks, l);
          };
          assert(all_timers_within_turn(self.timers@, now_ticks, Set::empty())) by {
            reveal(all_timers_within_turn);
            assert forall|l: int| #![auto] 0 <= l < LEVELS implies
              super::wheel_math::pos_for_level_spec(self.current_tick, l)
                <= super::wheel_math::pos_for_level_spec(now_ticks, l) by {
              super::wheel_math::lemma_pos_mono(self.current_tick, now_ticks, l);
            };
          };
          assert(all_slots_earliest_wf(self.levels, now_ticks, now_ticks, LEVELS as int)) by {
            reveal(all_slots_earliest_wf);
            assert forall|l: int, s: int|
              0 <= l < LEVELS && 0 <= s < LEVEL_SIZE && #[trigger] self.levels[l].heads[s] != NIL
              implies slot_earliest_for_tick(self.levels[l].earliest[s], l, s, now_ticks)
            by {
              assert(self.levels[l].is_marked_spec(s as usize));
              let e = self.levels[l].earliest[s];
              super::wheel_math::lemma_pos_gt_implies_deadline_gt(e, now_ticks, l);
            };
          };
        }
        #[cfg(verus_keep_ghost)]
        let pre_clock = snapshot_clock(self);
        self.current_tick = now_ticks;
        #[cfg(verus_keep_ghost)]
        proof! {
          assert forall|id: TimerId| #[trigger] self.is_undelivered_spec(id)
            implies old(self).is_undelivered_spec(id) || old(self).is_active_spec(id) by {
            assert(pre_clock@.is_undelivered_spec(id));
          };
          assert forall|id: TimerId| #[trigger] self.is_active_spec(id)
            implies old(self).is_active_spec(id) by {
            assert(pre_clock@.is_active_spec(id));
          };
        }
        return;
      }
      #[cfg(verus_keep_ghost)]
      proof! {
        let target = (next - 1) as u64;
        assert forall|i: int|
          0 <= i < self.timers@.len()
            && #[trigger] self.timers@[i].entry.pending_index == ACTIVE_TIMER
          implies timer_placed_for_tick(self.timers@[i], target)
        by {
          let tm = self.timers@[i];
          let l = tm.level as int;
          let s = tm.slot as usize;
          assert(self.slot_list_at(l, s as int).contains(i as u32));
          assert(slot_list_wf(self.levels, self.timers@, self.slot_lists@, l, s as int, Set::empty()));
          assert(self.levels[l].heads[s as int] != NIL) by {
            reveal(slot_list_wf);
          };
          assert(self.levels[l].is_marked_spec(s));
          assert(super::wheel_math::pos_for_level_spec(target, l)
            < super::wheel_math::pos_for_level_spec(tm.entry.deadline_ticks, l));
          super::wheel_math::lemma_pos_gt_implies_deadline_gt(tm.entry.deadline_ticks, target, l);
          super::wheel_math::lemma_pos_mono(self.current_tick, target, l);
        };
        assert(all_timers_within_turn(self.timers@, target, Set::empty())) by {
          reveal(all_timers_within_turn);
          assert forall|l: int| #![auto] 0 <= l < LEVELS implies
            super::wheel_math::pos_for_level_spec(self.current_tick, l)
              <= super::wheel_math::pos_for_level_spec(target, l) by {
            super::wheel_math::lemma_pos_mono(self.current_tick, target, l);
          };
        };
        assert(all_slots_earliest_wf(self.levels, target, target, LEVELS as int)) by {
          reveal(all_slots_earliest_wf);
          assert forall|l: int, s: int|
            0 <= l < LEVELS && 0 <= s < LEVEL_SIZE && #[trigger] self.levels[l].heads[s] != NIL
            implies slot_earliest_for_tick(self.levels[l].earliest[s], l, s, target)
          by {
            assert(self.levels[l].is_marked_spec(s as usize));
            let e = self.levels[l].earliest[s];
            super::wheel_math::lemma_pos_gt_implies_deadline_gt(e, target, l);
          };
        };
      }
      #[cfg(verus_keep_ghost)]
      let pre_clock = snapshot_clock(self);
      self.current_tick = next - 1;
      #[cfg(verus_keep_ghost)]
      proof! {
        assert forall|id: TimerId| #[trigger] old(self).is_undelivered_spec(id)
          implies self.is_undelivered_spec(id) by {};
        assert forall|id: TimerId| #[trigger] self.is_undelivered_spec(id)
          implies old(self).is_undelivered_spec(id) || old(self).is_active_spec(id) by {
          assert(pre_clock@.is_undelivered_spec(id));
        };
        assert forall|id: TimerId| #[trigger] self.is_active_spec(id)
          implies old(self).is_active_spec(id) by {
          assert(pre_clock@.is_active_spec(id));
        };
        assert forall|id: TimerId| #[trigger] old(self).is_active_spec(id)
          && !self.is_active_spec(id)
          implies self.is_undelivered_spec(id) by {};
      }
      self.tick();
    }
  }
}

#[cfg_attr(verus_keep_ghost, verifier::external)]
impl Clock {
  #[cfg(test)]
  pub(crate) fn new() -> Self {
    Self::with_capacity(64)
  }

  #[cfg(test)]
  pub(crate) fn with_capacity(capacity: usize) -> Self {
    match Self::with_capacity_in(capacity, crate::alloc::test_alloc()) {
      Ok(clock) => clock,
      Err(AllocError) => {
        crate::alloc::oom(core::alloc::Layout::new::<TimerSlot>())
      }
    }
  }

  /// Yields the timers that have fired, each once.
  ///
  /// # Panics
  ///
  /// A tracked timer fires at most once per poll, so a poll that yields
  /// more timers than are tracked would never end; it panics instead.
  #[inline]
  pub fn poll_expired(&mut self) -> impl Iterator<Item = TimerId> + '_ {
    let tracked = self.len();
    at_most(tracked, ExpiredIterator { clock: self })
  }
}

/// Yields what `timers` does, panicking once it yields more than `max`.
#[cfg_attr(verus_keep_ghost, verifier::external)]
pub(super) fn at_most(
  max: usize,
  timers: impl Iterator<Item = TimerId>,
) -> impl Iterator<Item = TimerId> {
  let mut left = max;
  timers.inspect(move |_| {
    assert!(left > 0, "clock: a poll fired more timers than the {max} tracked");
    left -= 1;
  })
}

#[cfg_attr(verus_keep_ghost, verifier::external)]
struct ExpiredIterator<'a> {
  clock: &'a mut Clock,
}

#[cfg_attr(verus_keep_ghost, verifier::external)]
impl Iterator for ExpiredIterator<'_> {
  type Item = TimerId;

  #[inline]
  fn next(&mut self) -> Option<Self::Item> {
    self.clock.pop_expired()
  }

  #[inline]
  fn fold<B, F>(mut self, mut accum: B, mut f: F) -> B
  where
    F: FnMut(B, Self::Item) -> B,
  {
    if self.clock.pending_has_stale {
      for id in self.by_ref() {
        accum = f(accum, id);
      }
      return accum;
    }

    // One pass per fired entry: the cursor moves one on each, and `f`
    // cannot reach the clock to add any.
    for _ in self.clock.pending_index..self.clock.pending_fire.len() {
      let id = self.clock.pending_fire[self.clock.pending_index];
      assert!(
        self.clock.pending_is_live(self.clock.pending_index),
        "clock: delivering stale timer {id}, which is not marked stale",
      );
      self.clock.pending_index += 1;

      accum = f(accum, id);
    }
    assert_eq!(
      self.clock.pending_index,
      self.clock.pending_fire.len(),
      "clock: fired timers left undelivered"
    );

    self.clock.pending_fire.clear();
    self.clock.pending_index = 0;
    accum
  }
}

#[cfg(test)]
mod tests {
  use alloc_crate::vec;
  #[cfg(verus_keep_ghost)]
  use vstd::prelude::*;

  use alloc_crate::vec::Vec;
  use std::time::Duration;

  use super::{ACTIVE_TIMER, LEVEL_SIZE, NIL};
  use crate::time::{Clock, TimerId};

  fn collect_expired(clock: &mut Clock) -> Vec<TimerId> {
    clock.poll_expired().collect()
  }

  #[test]
  fn schedule_and_poll_after_manual_advance() {
    let mut clock = Clock::new();
    clock.schedule(1, Duration::from_millis(1));

    assert!(collect_expired(&mut clock).is_empty());

    clock.advance_by(1);
    assert_eq!(collect_expired(&mut clock), vec![1]);
    assert!(collect_expired(&mut clock).is_empty());
  }

  #[test]
  fn next_deadline_uses_logical_tick() {
    let mut clock = Clock::new();
    assert_eq!(clock.next_deadline(), None);

    clock.schedule(1, Duration::from_millis(10));
    assert_eq!(clock.next_deadline(), Some(Duration::from_millis(10)));

    clock.advance_by(4);
    assert_eq!(clock.next_deadline(), Some(Duration::from_millis(6)));

    clock.advance_by(6);
    assert_eq!(clock.next_deadline(), None);
  }

  #[test]
  fn expires_in_deadline_order() {
    let mut clock = Clock::new();

    clock.schedule(3, Duration::from_millis(30));
    clock.schedule(1, Duration::from_millis(10));
    clock.schedule(2, Duration::from_millis(20));

    clock.advance_by(30);
    assert_eq!(collect_expired(&mut clock), vec![1, 2, 3]);
  }

  #[test]
  fn remove_prevents_future_fire() {
    let mut clock = Clock::new();
    clock.schedule(1, Duration::from_millis(5));
    assert!(clock.remove(1));

    clock.advance_by(10);
    assert!(collect_expired(&mut clock).is_empty());
  }

  #[test]
  fn remove_after_firing_but_before_drain_suppresses_delivery() {
    let mut clock = Clock::new();
    clock.schedule(1, Duration::from_millis(1));

    clock.advance_by(1);
    assert!(clock.remove(1));
    assert!(collect_expired(&mut clock).is_empty());
  }

  #[test]
  fn partial_drain_distinguishes_consumed_and_pending_timers() {
    let mut clock = Clock::new();
    clock.schedule(1, Duration::from_millis(1));
    clock.schedule(2, Duration::from_millis(1));
    clock.advance_by(1);

    let mut expired = clock.poll_expired();
    assert_eq!(expired.next(), Some(1));
    drop(expired);

    clock.schedule(1, Duration::from_millis(1));
    assert!(clock.remove(2));
    assert!(collect_expired(&mut clock).is_empty());

    clock.advance_by(1);
    assert_eq!(collect_expired(&mut clock), vec![1]);
  }

  #[test]
  fn rescheduling_active_timer_replaces_deadline() {
    let mut clock = Clock::new();
    clock.schedule(1, Duration::from_millis(2));
    clock.schedule(1, Duration::from_millis(5));

    clock.advance_by(2);
    assert!(collect_expired(&mut clock).is_empty());

    clock.advance_by(3);
    assert_eq!(collect_expired(&mut clock), vec![1]);
  }

  #[test]
  fn rescheduling_fired_timer_suppresses_pending_expiration() {
    let mut clock = Clock::new();
    clock.schedule(1, Duration::from_millis(1));
    clock.advance_by(1);

    clock.schedule(1, Duration::from_millis(1));
    assert!(collect_expired(&mut clock).is_empty());

    clock.advance_by(1);
    assert_eq!(collect_expired(&mut clock), vec![1]);
  }

  #[test]
  fn stale_pending_index_does_not_cancel_another_timer() {
    let mut clock = Clock::new();
    clock.schedule(1, Duration::from_millis(1));
    clock.advance_by(1);
    assert_eq!(collect_expired(&mut clock), vec![1]);

    clock.schedule(2, Duration::from_millis(1));
    clock.advance_by(1);
    assert!(clock.remove(1));
    assert_eq!(collect_expired(&mut clock), vec![2]);
  }

  #[test]
  fn newer_generation_replaces_timer_in_the_same_slot() {
    let mut clock = Clock::new();
    let old_id = 7;
    let new_id = (1_u64 << 32) | 7;
    clock.schedule(old_id, Duration::from_millis(1));
    clock.schedule(new_id, Duration::from_millis(2));

    clock.advance_by(1);
    assert!(collect_expired(&mut clock).is_empty());
    assert!(!clock.remove(old_id));

    clock.advance_by(1);
    assert_eq!(collect_expired(&mut clock), vec![new_id]);
  }

  #[test]
  fn far_timer_does_not_fire_early() {
    let mut clock = Clock::new();
    clock.schedule(1, Duration::from_millis(500));

    clock.advance_by(499);
    assert!(collect_expired(&mut clock).is_empty());

    clock.advance_by(1);
    assert_eq!(collect_expired(&mut clock), vec![1]);
  }

  #[test]
  fn timers_expire_across_level0_boundary() {
    let mut clock = Clock::new();
    clock.schedule(1, Duration::from_millis(255));
    clock.schedule(2, Duration::from_millis(256));
    clock.schedule(3, Duration::from_millis(257));

    clock.advance_by(257);
    assert_eq!(collect_expired(&mut clock), vec![1, 2, 3]);
  }

  #[test]
  fn many_timers_all_fire_once() {
    let mut clock = Clock::new();

    for i in 1..=100 {
      clock.schedule(i, Duration::from_millis(i));
    }

    clock.advance_by(100);
    let expired = collect_expired(&mut clock);
    assert_eq!(expired.len(), 100);

    for (i, &id) in expired.iter().enumerate() {
      assert_eq!(id, (i + 1) as u64);
    }

    assert!(collect_expired(&mut clock).is_empty());
  }

  #[test]
  fn zero_duration_still_waits_one_tick() {
    let mut clock = Clock::new();
    clock.schedule(1, Duration::ZERO);

    assert!(collect_expired(&mut clock).is_empty());
    clock.advance_by(1);
    assert_eq!(collect_expired(&mut clock), vec![1]);
  }

  #[test]
  fn sub_millisecond_duration_rounds_up() {
    let mut clock = Clock::new();
    clock.schedule(1, Duration::from_micros(1_500));

    clock.advance_by(1);
    assert!(collect_expired(&mut clock).is_empty());

    clock.advance_by(1);
    assert_eq!(collect_expired(&mut clock), vec![1]);
  }

  #[test]
  fn a_timer_too_far_out_does_not_fire_at_once() {
    let mut clock = Clock::new();
    clock.advance_by(5);
    clock.schedule(1, Duration::MAX);
    clock.advance_by(1);
    assert!(collect_expired(&mut clock).is_empty());
  }

  #[test]
  fn duration_to_ticks_rounds_up_and_saturates() {
    assert_eq!(Clock::duration_to_ticks(Duration::ZERO), 1);
    assert_eq!(Clock::duration_to_ticks(Duration::from_nanos(1)), 1);
    assert_eq!(Clock::duration_to_ticks(Duration::from_nanos(999_999)), 1);
    assert_eq!(Clock::duration_to_ticks(Duration::from_millis(1)), 1);
    assert_eq!(Clock::duration_to_ticks(Duration::from_nanos(1_000_001)), 2);
    assert_eq!(Clock::duration_to_ticks(Duration::from_secs(1)), 1_000);
    assert_eq!(Clock::duration_to_ticks(Duration::new(1, 1)), 1_001);
    assert_eq!(Clock::duration_to_ticks(Duration::MAX), u64::MAX);
    // Exact boundary at u64::MAX milliseconds.
    let max_secs = u64::MAX / 1_000;
    let rem_ms = (u64::MAX % 1_000) as u32;
    assert_eq!(
      Clock::duration_to_ticks(Duration::new(
        max_secs,
        (rem_ms - 1) * 1_000_000
      )),
      u64::MAX - 1
    );
    assert_eq!(
      Clock::duration_to_ticks(Duration::new(max_secs, rem_ms * 1_000_000)),
      u64::MAX
    );
    assert_eq!(
      Clock::duration_to_ticks(Duration::new(max_secs, rem_ms * 1_000_000 + 1)),
      u64::MAX
    );
  }

  /// Every wheel level, and the boundaries between them, fire exactly on the
  /// deadline when the clock skips idle ticks.
  #[test]
  fn skipping_idle_ticks_fires_every_level_on_time() {
    let deadlines: [u64; 10] = [
      1,
      255,
      256,
      257,
      65_535,
      65_536,
      70_000,
      (1 << 24) + 5,
      (1 << 32) + 7,
      (1 << 33) + 300,
    ];
    let mut clock = Clock::new();
    for (id, &deadline) in deadlines.iter().enumerate() {
      clock.schedule_at(id as TimerId, deadline);
    }
    let mut sorted: Vec<(u64, TimerId)> = deadlines
      .iter()
      .enumerate()
      .map(|(id, &deadline)| (deadline, id as TimerId))
      .collect();
    sorted.sort_unstable();
    for (deadline, id) in sorted {
      assert_eq!(clock.earliest_active_deadline(), Some(deadline));
      clock.advance_to(deadline - 1);
      assert!(collect_expired(&mut clock).is_empty(), "{id} fired early");
      clock.advance_to(deadline);
      assert_eq!(collect_expired(&mut clock), vec![id], "at {deadline}");
      // A level that keeps or miscounts its entries is never idle, and the
      // gaps ahead are then stepped a tick at a time: fail here instead.
      assert_wheel_counts(&clock);
    }
  }

  /// Every scheduled timer is in the list of the wheel slot it says, and
  /// only those: due after now, no earlier than the slot's recorded
  /// earliest. A slot is marked exactly while its list has timers.
  fn assert_wheel_counts(clock: &Clock) {
    let now = clock.current_tick;
    let mut linked = 0;
    for (level, wheel) in clock.levels.iter().enumerate() {
      for slot in 0..LEVEL_SIZE {
        let head = wheel.heads[slot];
        let marked = wheel.occupied[slot / 64] & (1 << (slot % 64)) != 0;
        assert_eq!(marked, head != NIL, "level {level} slot {slot} mark");
        if head == NIL {
          continue;
        }
        let mut at = head;
        // A list that does not come back round to its head within the
        // table is broken: fail instead of walking it for ever.
        let mut closed = false;
        for _ in 0..clock.timers.len() {
          let timer = clock.timers[at as usize];
          assert_eq!(
            timer.entry.pending_index, ACTIVE_TIMER,
            "{} linked",
            timer.id
          );
          assert_eq!(
            (timer.level as usize, timer.slot as usize),
            (level, slot)
          );
          let deadline = timer.entry.deadline_ticks;
          assert!(
            deadline > now,
            "{} due at {deadline}, left at {now}",
            timer.id
          );
          assert!(
            wheel.earliest[slot] <= deadline,
            "{} before its slot's earliest",
            timer.id
          );
          assert_eq!(clock.timers[timer.next as usize].prev, at, "list links");
          linked += 1;
          at = timer.next;
          if at == head {
            closed = true;
            break;
          }
        }
        assert!(closed, "level {level} slot {slot}: the list does not close");
      }
    }
    let scheduled = clock
      .timers
      .as_slice()
      .iter()
      .filter(|timer| timer.entry.pending_index == ACTIVE_TIMER)
      .count();
    assert_eq!(linked, scheduled, "scheduled timers in the wheel");
  }

  #[test]
  fn idle_gap_is_skipped_not_stepped() {
    let mut clock = Clock::new();
    let day = 24 * 60 * 60 * 1000 / super::TICK_MS;
    let start = std::time::Instant::now();
    clock.advance_to(day);
    clock.schedule(1, Duration::from_millis(5));
    clock.advance_to(day * 2);
    assert_eq!(collect_expired(&mut clock), vec![1]);
    // Miri runs every step thousands of times slower, so no time bound
    // tells a skipped gap from a stepped one there.
    if !cfg!(miri) {
      assert!(start.elapsed() < Duration::from_millis(100));
    }
  }

  /// Wheel entries index timer slots unchecked, so asking for fewer slots
  /// must never drop any.
  #[test]
  fn timer_slots_never_shrink() {
    let mut clock = Clock::new();
    clock.schedule(9, Duration::from_millis(5));
    let len = clock.timers.len();
    assert!(len >= 10);
    clock.grow_timer_slots(1).unwrap();
    assert_eq!(clock.timers.len(), len);
    clock.advance_by(5);
    assert_eq!(collect_expired(&mut clock), vec![9]);
  }

  /// Removed and rescheduled timers leave the wheel at once; the ones still
  /// scheduled keep firing on time.
  #[test]
  fn removed_timers_leave_the_wheel() {
    let mut clock = Clock::new();
    // One long timer that stays, behind many that are removed.
    clock.schedule(0, Duration::from_secs(600));
    for round in 0..3u64 {
      for slot in 1..1000u64 {
        let id = (round << 32) | slot;
        clock.schedule(id, Duration::from_secs(600));
        assert!(clock.remove(id));
      }
    }
    for n in 0..1000u64 {
      clock.schedule(1, Duration::from_secs(600 + n));
    }
    assert_wheel_counts(&clock);

    clock.advance_to(600_000 - 1);
    assert!(collect_expired(&mut clock).is_empty());
    clock.advance_to(600_000);
    assert_eq!(collect_expired(&mut clock), vec![0]);
  }

  #[test]
  fn mixed_operations_keep_the_wheel_consistent() {
    let mut clock = Clock::with_capacity(16);
    let mut state = 0x9E37_79B9_7F4A_7C15u64;
    let mut next = move || {
      state ^= state << 13;
      state ^= state >> 7;
      state ^= state << 17;
      state
    };
    for _ in 0..if cfg!(miri) { 300 } else { 20_000 } {
      let roll = next();
      let id = (next() % 4) << 32 | (next() % 16);
      match roll % 5 {
        0 | 1 => clock.schedule_at(id, clock.current_tick() + next() % 70_000),
        2 => {
          clock.remove(id);
        }
        3 => clock.advance_by(next() % 300),
        _ => {
          for id in collect_expired(&mut clock) {
            if next() % 2 == 0 {
              clock.remove(id);
            }
          }
        }
      }
      assert_wheel_counts(&clock);
    }
  }

  #[test]
  fn the_earliest_deadline_is_exact_on_every_level() {
    for deadline in [5, 300, 70_000, (1 << 24) + 5, (1 << 33) + 300] {
      let mut clock = Clock::new();
      clock.schedule_at(1, deadline);
      clock.schedule_at(2, deadline + 1);
      assert_eq!(
        clock.earliest_active_deadline(),
        Some(deadline),
        "{deadline}"
      );
    }
  }

  #[test]
  fn removing_a_slots_earliest_timer_leaves_its_deadline_once() {
    let mut clock = Clock::new();
    // Both in level 1, slot 1: ticks 256 to 511.
    clock.schedule_at(1, 300);
    clock.schedule_at(2, 400);
    assert!(clock.remove(1));
    // No timer is due before 300 still, and nothing fires there.
    assert_eq!(clock.earliest_active_deadline(), Some(300));
    clock.advance_to(300);
    assert!(collect_expired(&mut clock).is_empty());
    // Moved to level 0 on the way, where its deadline is exact.
    assert_eq!(clock.earliest_active_deadline(), Some(400));
    clock.advance_to(400);
    assert_eq!(collect_expired(&mut clock), vec![2]);
  }

  /// Level 3 holds timers more than a turn of it away in the slots before
  /// nearer ones: the earliest is looked for in every slot there.
  #[test]
  fn a_timer_beyond_a_turn_of_the_top_level_is_not_the_earliest() {
    let mut clock = Clock::new();
    let far = (1 << 33) + (1 << 24) + 7; // Level 3, slot 1, two turns on.
    let near = 2 * (1 << 24) + 5; // Level 3, slot 2.
    clock.schedule_at(1, far);
    clock.schedule_at(2, near);
    assert_eq!(clock.earliest_active_deadline(), Some(near));
    clock.advance_to(near);
    assert_eq!(collect_expired(&mut clock), vec![2]);
    assert_eq!(clock.earliest_active_deadline(), Some(far));
  }

  /// The search for a busy slot goes round to the slots behind where it
  /// started, in the same 64-slot word too.
  #[test]
  fn a_timer_behind_the_clock_in_its_slot_word_is_found() {
    let mut clock = Clock::new();
    clock.advance_to(10);
    // Level 0, slot 5: behind slot 11, where the search starts.
    clock.schedule_at(1, 261);
    assert_eq!(clock.earliest_active_deadline(), Some(261));
    clock.advance_to(261);
    assert_eq!(collect_expired(&mut clock), vec![1]);
  }

  /// Every busy slot of the top level is looked at: a word's lowest one
  /// need not hold the earliest, and nor need the first word.
  #[test]
  fn the_top_level_earliest_is_found_in_any_slot_word() {
    let mut clock = Clock::new();
    let far = (1 << 32) + 67 * (1 << 24) + 7; // Level 3, slot 67, a turn on.
    let near = 70 * (1 << 24) + 5; // Level 3, slot 70: the same word.
    clock.schedule_at(1, far);
    clock.schedule_at(2, near);
    assert_eq!(clock.earliest_active_deadline(), Some(near));
  }

  #[test]
  fn timers_due_at_one_tick_fire_in_the_order_they_were_scheduled() {
    let mut clock = Clock::new();
    // On level 1, then moved down together.
    for id in [3, 1, 2] {
      clock.schedule_at(id, 700);
    }
    clock.advance_to(700);
    assert_eq!(collect_expired(&mut clock), vec![3, 1, 2]);
  }

  #[test]
  fn a_timer_replaced_in_its_slot_fires_as_the_newer_one() {
    let (older, newer) = (1, (1 << 32) | 1);
    let mut clock = Clock::new();
    // Same slot and deadline, on level 1: only the generation differs.
    clock.schedule_at(older, 512);
    clock.schedule_at(newer, 512);
    clock.advance_to(512);
    assert_eq!(collect_expired(&mut clock), vec![newer]);
  }

  #[test]
  fn a_rescheduled_timer_does_not_fire_at_its_old_deadline() {
    let mut clock = Clock::new();
    // Level 1, due exactly when its slot comes round at tick 512.
    clock.schedule_at(1, 512);
    clock.schedule_at(1, 2_000);
    clock.advance_to(512);
    assert!(collect_expired(&mut clock).is_empty(), "fired at 512");
    clock.advance_to(2_000);
    assert_eq!(collect_expired(&mut clock), vec![1]);
  }

  #[test]
  #[should_panic(expected = "which is not marked stale")]
  fn delivering_an_unmarked_stale_timer_panics() {
    let mut clock = Clock::new();
    clock.schedule_at(1, 5);
    clock.advance_to(5);
    // Rescheduled after firing and before delivery: the fired entry is
    // stale, but the flag saying so is lost.
    clock.schedule_at(1, 50);
    clock.pending_has_stale = false;
    collect_expired(&mut clock);
  }

  #[test]
  fn timers_already_delivered_leave_delivery_on_its_fast_path() {
    let mut clock = Clock::new();
    clock.schedule_at(1, 5);
    clock.schedule_at(2, 5);
    clock.advance_to(5);
    assert_eq!(collect_expired(&mut clock), vec![1, 2]);
    // Delivered, then removed or rescheduled: nothing pending goes stale.
    assert!(clock.remove(1));
    clock.schedule_at(2, 50);
    assert!(!clock.pending_has_stale);
  }

  /// Random step sequences against a reference model of the wheel.
  mod model {
    use super::*;
    use proptest::prelude::*;
    use std::collections::HashMap;

    #[derive(Clone, Debug)]
    enum Step {
      Schedule {
        slot: u32,
        generation: u32,
        delay: u64,
      },
      Remove {
        slot: u32,
        generation: u32,
      },
      Advance(u64),
      /// Takes at most this many expired timers, or all of them.
      Poll(Option<usize>),
    }

    /// Delays and advances spanning every wheel level.
    fn ticks() -> impl Strategy<Value = u64> {
      prop_oneof![
        4 => 0..300u64,
        2 => 0..70_000u64,
        1 => 0..(1u64 << 26),
      ]
    }

    fn step() -> impl Strategy<Value = Step> {
      prop_oneof![
        4 => (0..8u32, 0..3u32, ticks()).prop_map(|(slot, generation, delay)| {
          Step::Schedule { slot, generation, delay }
        }),
        2 => (0..8u32, 0..3u32)
          .prop_map(|(slot, generation)| Step::Remove { slot, generation }),
        3 => ticks().prop_map(Step::Advance),
        2 => prop::option::of(0..4usize).prop_map(Step::Poll),
      ]
    }

    fn id(slot: u32, generation: u32) -> TimerId {
      (u64::from(generation) << 32) | u64::from(slot)
    }

    #[derive(Clone, Copy, Debug)]
    struct Timer {
      id: TimerId,
      deadline: u64,
      delivered: bool,
    }

    /// The clock under test, and what it should hold.
    struct Model {
      clock: Clock,
      timers: HashMap<u32, Timer>,
      now: u64,
      /// A scheduled timer taken out of the wheel may leave its deadline
      /// as its slot's earliest: then that is only a bound.
      exact: bool,
    }

    fn run(steps: Vec<Step>) {
      let mut model = Model {
        // Smaller than the slots used, so the timer table grows.
        clock: Clock::with_capacity(4),
        timers: HashMap::new(),
        now: 0,
        exact: true,
      };
      for step in steps {
        match step {
          Step::Schedule { slot, generation, delay } => {
            run_schedule(&mut model, slot, generation, delay);
          }
          Step::Remove { slot, generation } => {
            run_remove(&mut model, slot, generation);
          }
          Step::Advance(by) => {
            model.now += by;
            model.clock.advance_by(by);
            assert_eq!(model.clock.current_tick(), model.now);
          }
          Step::Poll(limit) => run_poll(&mut model, limit),
        }
        run_check(&model);
      }
    }

    /// A [`Step::Schedule`] of [`run`]: a newer timer in the same slot
    /// replaces the older one.
    fn run_schedule(model: &mut Model, slot: u32, generation: u32, delay: u64) {
      let id = id(slot, generation);
      let now = model.now;
      if model.timers.get(&slot).is_some_and(|t| t.deadline > now) {
        model.exact = false;
      }
      model.clock.schedule_at(id, now + delay);
      let deadline = (now + delay).max(now + 1);
      model.timers.insert(slot, Timer { id, deadline, delivered: false });
    }

    /// A [`Step::Remove`] of [`run`]: only the timer the slot tracks goes.
    fn run_remove(model: &mut Model, slot: u32, generation: u32) {
      let id = id(slot, generation);
      let tracked = model.timers.get(&slot).is_some_and(|t| t.id == id);
      assert_eq!(model.clock.remove(id), tracked, "remove({id:#x})");
      if tracked {
        if model.timers[&slot].deadline > model.now {
          model.exact = false;
        }
        model.timers.remove(&slot);
      }
    }

    /// A [`Step::Poll`] of [`run`]: what is delivered is due, once, and
    /// in deadline order.
    fn run_poll(model: &mut Model, limit: Option<usize>) {
      let got: Vec<TimerId> = if let Some(limit) = limit {
        model.clock.poll_expired().take(limit).collect()
      } else {
        // `for_each` takes the iterator's `fold`, as the driver does.
        let mut got = Vec::new();
        model.clock.poll_expired().for_each(|id| got.push(id));
        got
      };
      let now = model.now;
      for &id in &got {
        let timer = model
          .timers
          .get_mut(&(id as u32))
          .filter(|t| t.id == id)
          .unwrap_or_else(|| panic!("delivered untracked timer {id:#x}"));
        assert!(timer.deadline <= now, "{id:#x} delivered early");
        assert!(!timer.delivered, "{id:#x} delivered twice");
        timer.delivered = true;
      }
      let latest = got
        .iter()
        .map(|id| model.timers[&(*id as u32)].deadline)
        .max()
        .unwrap_or(0);
      let due: Vec<_> = model
        .timers
        .values()
        .filter(|t| t.deadline <= now && !t.delivered)
        .collect();
      for timer in &due {
        assert!(
          timer.deadline >= latest,
          "{:#x} due at {} still pending after one due at {latest}",
          timer.id,
          timer.deadline
        );
      }
      if limit.is_none() {
        assert!(due.is_empty(), "polling everything leaves none: {due:?}");
      }
    }

    /// What [`run`] checks after every step: the wheel is consistent,
    /// tracks what the model does, and bounds its earliest deadline.
    fn run_check(model: &Model) {
      let Model { clock, timers, now, exact } = model;
      let now = *now;
      assert_wheel_counts(clock);
      assert_eq!(clock.is_empty(), timers.is_empty());
      for timer in timers.values() {
        assert!(clock.contains(timer.id), "{:#x} is tracked", timer.id);
      }
      let earliest =
        timers.values().filter(|t| t.deadline > now).map(|t| t.deadline).min();
      let bound = clock.earliest_active_deadline();
      assert_eq!(
        bound.is_some(),
        earliest.is_some(),
        "a bound iff a timer is scheduled"
      );
      if *exact {
        assert_eq!(bound, earliest);
      } else if let (Some(bound), Some(earliest)) = (bound, earliest) {
        assert!(now < bound, "{bound} for {earliest} at {now}");
        assert!(bound <= earliest, "{bound} for {earliest} at {now}");
      }
      if timers.values().any(|t| t.deadline <= now && !t.delivered) {
        assert!(clock.has_expired(), "an undelivered timer is due");
      }
    }

    /// Miri runs each step thousands of times slower.
    const STEPS: usize = if cfg!(miri) { 16 } else { 120 };

    proptest! {
      #[test]
      fn clock_matches_model(
        steps in prop::collection::vec(step(), 0..STEPS),
      ) {
        run(steps);
      }
    }
  }
}

#[cfg(kani)]
mod kani_proofs {
  use super::*;

  #[kani::proof]
  fn wheel_mark_unmark_isolated() {
    let mut wheel = Wheel::new();
    let slot: usize = kani::any();
    let other: usize = kani::any();
    kani::assume(slot < LEVEL_SIZE);
    kani::assume(other < LEVEL_SIZE);

    wheel.mark(slot);
    assert!(wheel.is_marked(slot));
    if other != slot {
      assert!(!wheel.is_marked(other));
    }

    wheel.unmark(slot);
    assert!(!wheel.is_marked(slot));
  }

  #[kani::proof]
  #[kani::unwind(6)]
  fn wheel_first_from_finds_single_marked() {
    let mut wheel = Wheel::new();
    let slot: usize = kani::any();
    let start: usize = kani::any();
    kani::assume(slot < LEVEL_SIZE);
    kani::assume(start < LEVEL_SIZE);

    wheel.mark(slot);
    assert_eq!(wheel.first_from(start), Some(slot));
  }

  #[kani::proof]
  fn ticks_duration_scales_by_tick_ms() {
    let ticks: u64 = kani::any();
    kani::assume(ticks < 10_000);
    let dur = ticks_duration(ticks);
    assert_eq!(dur, Duration::from_millis(ticks * TICK_MS));
  }

  #[kani::proof]
  #[kani::unwind(4)]
  fn clock_schedule_and_remove() {
    let Ok(mut clock) = Clock::with_capacity_in(2, crate::alloc::test_alloc())
    else {
      return;
    };
    clock.schedule_at(0, 2);
    assert!(clock.contains(0));
    assert!(!clock.is_empty());
    assert!(clock.remove(0));
    assert!(!clock.remove(0));
    assert!(clock.is_empty());
  }
}
