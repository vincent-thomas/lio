//! Structured concurrency and batching models: [`join()`], [`select()`], [`Group`], and [`batch`].
//!
//! - [`join()`] polls `2..=8` models concurrently and waits for **all** arms to
//!   finish so partial progress and owned buffers are never lost.
//! - [`select()`] polls `2..=8` `&mut Option<M>` (or [`select_stream`] / `&mut Group<M>`)
//!   arms in one turn, clears a winning `&mut Option<M>` arm to `None`, and
//!   leaves losing arms untouched.
//! - [`Group`] manages `0..N` homogeneous child models intrusively inside
//!   `Lio`'s task slab with $O(1)$ per-completion wakeup and cancels remaining
//!   children when dropped.
//! - [`batch`] submits `2..=8` independent leaf operations in one backend
//!   `submit` call.

use alloc_crate::vec::Vec;
use core::alloc::Allocator;
use core::fmt;
use core::marker::PhantomData;

use crate::alloc::{AllocHandle, AllocRc};
use crate::backend::sys::Link;
use crate::driver::ops::NO_IDX;
use crate::driver::tasks::TaskFlavor;
use crate::driver::{DriverInner, Full, WeakDriver, drain_pending_wakers};
use crate::handle::Handle;
use crate::model::{
  Cx, Io, Leaf, Next, OpModel, OpStream, Step, SubmitStart, Ticket,
};
use crate::slab::SlabKey;
use core::cell::RefCell;

mod sealed {
  use super::{
    AllocHandle, Allocator, Cx, Handle, Leaf, OpModel, SlabKey, Step, Ticket,
    Vec,
  };

  pub trait JoinPoll {
    type Output;

    fn poll_join<'a>(&mut self, cx: Cx<'a>) -> Step<'a, Self::Output>;
  }

  pub enum ArmPoll<T> {
    Disabled,
    Pending,
    Ready(T),
  }

  pub trait SelectArm {
    type Output;

    fn poll_select(&mut self, cx: &mut Cx<'_>) -> ArmPoll<Self::Output>;
  }

  pub trait SelectPoll {
    type Output;

    fn poll_arms<'a>(&mut self, cx: Cx<'a>) -> Step<'a, Self::Output>;
  }

  pub trait Joinable {
    type State: JoinPoll<Output = Self::Output>;
    type Output;

    fn into_state(self) -> Self::State;
  }

  pub enum JoinArm<M: OpModel> {
    Running(M),
    Done(Option<M::Item>),
  }

  pub trait Batchable {
    type State: BatchPoll<Output = Self::Output>;
    type Output;

    fn into_batch_state(self) -> Self::State;
  }

  pub trait IntoLeaf {
    type State: 'static;
    type Out;

    fn into_leaf(self) -> Leaf<Self::State, Self::Out>;
  }

  pub enum BatchSlot<S: 'static, Out> {
    Pending(Leaf<S, Out>),
    Running {
      leaf: Leaf<S, Out>,
      ticket: Ticket<S>,
      fixed_handle: Option<Handle>,
    },
    Done(Option<Out>),
  }

  pub struct BatchTupleState<T> {
    pub(super) started: bool,
    pub(super) leader: Option<SlabKey>,
    pub(super) slots: T,
  }

  pub(super) type BatchSlotVec<S, Out> = Vec<BatchSlot<S, Out>, AllocHandle>;

  pub struct BatchVecState<L: IntoLeaf, A: Allocator> {
    pub(super) pending: Option<Vec<L, A>>,
    pub(super) started: bool,
    pub(super) leader: Option<SlabKey>,
    pub(super) slots: Option<BatchSlotVec<L::State, L::Out>>,
  }

  pub trait BatchPoll {
    type Output;

    fn poll_batch<'a>(&mut self, cx: Cx<'a>) -> Step<'a, Self::Output>;
  }
}

pub(crate) use sealed::IntoLeaf;
use sealed::{
  ArmPoll, BatchPoll, BatchSlot, BatchTupleState, BatchVecState, Batchable,
  JoinArm, JoinPoll, Joinable, SelectArm, SelectPoll,
};

pub struct Join<J: Joinable> {
  arms: J::State,
}

#[inline]
pub fn join<J: Joinable>(arms: J) -> Io<Join<J>> {
  Io::new(Join { arms: arms.into_state() })
}

impl<J: Joinable> OpModel for Join<J> {
  type Item = J::Output;

  #[inline]
  fn poll<'a>(&mut self, cx: Cx<'a>) -> Step<'a, Self::Item> {
    self.arms.poll_join(cx)
  }
}

impl<M: OpModel> JoinArm<M> {
  fn new(model: M) -> Self {
    Self::Running(model)
  }

  fn poll_arm(&mut self, cx: &mut Cx<'_>) -> bool {
    match self {
      Self::Running(m) => match m.poll(cx.reborrow()) {
        Step::Pending(_) => false,
        Step::Done(val, _) => {
          *self = Self::Done(Some(val));
          true
        }
      },
      Self::Done(_) => true,
    }
  }

  fn take_done(&mut self) -> M::Item {
    let Self::Done(slot) = self else {
      unreachable!("JoinArm::take_done before completion");
    };
    slot.take().unwrap_or_else(|| unreachable!("JoinArm output already taken"))
  }
}

macro_rules! impl_join_tuple {
  ($(($idx:tt, $M:ident)),+) => {
    impl<$($M: OpModel),+> Joinable for ($($M,)+) {
      type State = ($(JoinArm<$M>,)+);
      type Output = ($($M::Item,)+);

      #[inline]
      fn into_state(self) -> Self::State {
        ($(JoinArm::new(self.$idx),)+)
      }
    }

    impl<$($M: OpModel),+> JoinPoll for ($(JoinArm<$M>,)+) {
      type Output = ($($M::Item,)+);

      fn poll_join<'a>(&mut self, mut cx: Cx<'a>) -> Step<'a, Self::Output> {
        let mut all_done = true;
        $(
          all_done &= self.$idx.poll_arm(&mut cx);
        )+
        if all_done {
          Step::Done(($(self.$idx.take_done(),)+), cx)
        } else {
          Step::Pending(cx.park())
        }
      }
    }
  };
}

impl_join_tuple!((0, M0), (1, M1));
impl_join_tuple!((0, M0), (1, M1), (2, M2));
impl_join_tuple!((0, M0), (1, M1), (2, M2), (3, M3));
impl_join_tuple!((0, M0), (1, M1), (2, M2), (3, M3), (4, M4));
impl_join_tuple!((0, M0), (1, M1), (2, M2), (3, M3), (4, M4), (5, M5));
impl_join_tuple!((0, M0), (1, M1), (2, M2), (3, M3), (4, M4), (5, M5), (6, M6));
impl_join_tuple!(
  (0, M0),
  (1, M1),
  (2, M2),
  (3, M3),
  (4, M4),
  (5, M5),
  (6, M6),
  (7, M7)
);

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum Either<A, B> {
  Left(A),
  Right(B),
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum Branch3<A, B, C> {
  B0(A),
  B1(B),
  B2(C),
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum Branch4<A, B, C, D> {
  B0(A),
  B1(B),
  B2(C),
  B3(D),
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum Branch5<A, B, C, D, E> {
  B0(A),
  B1(B),
  B2(C),
  B3(D),
  B4(E),
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum Branch6<A, B, C, D, E, F> {
  B0(A),
  B1(B),
  B2(C),
  B3(D),
  B4(E),
  B5(F),
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum Branch7<A, B, C, D, E, F, G> {
  B0(A),
  B1(B),
  B2(C),
  B3(D),
  B4(E),
  B5(F),
  B6(G),
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum Branch8<A, B, C, D, E, F, G, H> {
  B0(A),
  B1(B),
  B2(C),
  B3(D),
  B4(E),
  B5(F),
  B6(G),
  B7(H),
}

impl<M: OpModel> SelectArm for &mut Option<M> {
  type Output = M::Item;

  fn poll_select(&mut self, cx: &mut Cx<'_>) -> ArmPoll<Self::Output> {
    let Some(model) = self.as_mut() else {
      return ArmPoll::Disabled;
    };
    match model.poll(cx.reborrow()) {
      Step::Pending(_) => ArmPoll::Pending,
      Step::Done(val, _) => {
        **self = None;
        ArmPoll::Ready(val)
      }
    }
  }
}

pub struct StreamSelect<'a, S: ?Sized>(pub &'a mut S);

#[inline]
pub fn select_stream<S: OpStream + ?Sized>(
  stream: &mut S,
) -> StreamSelect<'_, S> {
  StreamSelect(stream)
}

impl<S: OpStream + ?Sized> SelectArm for StreamSelect<'_, S> {
  type Output = Option<S::Item>;

  fn poll_select(&mut self, cx: &mut Cx<'_>) -> ArmPoll<Self::Output> {
    match self.0.poll_next(cx.reborrow()) {
      Next::Pending(_) => ArmPoll::Pending,
      Next::Item(item, _) => ArmPoll::Ready(Some(item)),
      Next::End(_) => ArmPoll::Ready(None),
    }
  }
}

pub struct Select<T> {
  arms: T,
}

#[inline]
pub fn select<T: SelectPoll>(arms: T) -> Select<T> {
  Select { arms }
}

impl<T: SelectPoll> OpModel for Select<T> {
  type Item = T::Output;

  #[inline]
  fn poll<'a>(&mut self, cx: Cx<'a>) -> Step<'a, Self::Item> {
    self.arms.poll_arms(cx)
  }
}

impl<A0: SelectArm, A1: SelectArm> SelectPoll for (A0, A1) {
  type Output = Either<A0::Output, A1::Output>;

  fn poll_arms<'a>(&mut self, mut cx: Cx<'a>) -> Step<'a, Self::Output> {
    let mut active = false;
    match self.0.poll_select(&mut cx) {
      ArmPoll::Ready(v) => return Step::Done(Either::Left(v), cx),
      ArmPoll::Pending => active = true,
      ArmPoll::Disabled => {}
    }
    match self.1.poll_select(&mut cx) {
      ArmPoll::Ready(v) => return Step::Done(Either::Right(v), cx),
      ArmPoll::Pending => active = true,
      ArmPoll::Disabled => {}
    }
    assert!(active, "lio::select polled with no active arms");
    Step::Pending(cx.park())
  }
}

macro_rules! impl_select_tuple {
  ($Out:ident, $(($idx:tt, $A:ident, $Var:ident)),+) => {
    impl<$($A: SelectArm),+> SelectPoll for ($($A,)+) {
      type Output = $Out<$($A::Output),+>;

      fn poll_arms<'a>(&mut self, mut cx: Cx<'a>) -> Step<'a, Self::Output> {
        let mut active = false;
        $(
          match self.$idx.poll_select(&mut cx) {
            ArmPoll::Ready(v) => return Step::Done($Out::$Var(v), cx),
            ArmPoll::Pending => active = true,
            ArmPoll::Disabled => {}
          }
        )+
        assert!(active, "lio::select polled with no active arms");
        Step::Pending(cx.park())
      }
    }
  };
}

impl_select_tuple!(Branch3, (0, A0, B0), (1, A1, B1), (2, A2, B2));
impl_select_tuple!(Branch4, (0, A0, B0), (1, A1, B1), (2, A2, B2), (3, A3, B3));
impl_select_tuple!(
  Branch5,
  (0, A0, B0),
  (1, A1, B1),
  (2, A2, B2),
  (3, A3, B3),
  (4, A4, B4)
);
impl_select_tuple!(
  Branch6,
  (0, A0, B0),
  (1, A1, B1),
  (2, A2, B2),
  (3, A3, B3),
  (4, A4, B4),
  (5, A5, B5)
);
impl_select_tuple!(
  Branch7,
  (0, A0, B0),
  (1, A1, B1),
  (2, A2, B2),
  (3, A3, B3),
  (4, A4, B4),
  (5, A5, B5),
  (6, A6, B6)
);
impl_select_tuple!(
  Branch8,
  (0, A0, B0),
  (1, A1, B1),
  (2, A2, B2),
  (3, A3, B3),
  (4, A4, B4),
  (5, A5, B5),
  (6, A6, B6),
  (7, A7, B7)
);

pub use crate::slab::SlabKey as ChildId;

/// Dynamic `0..N` child [`OpModel`] set yielding completions as an [`OpStream`]
/// with $O(1)$ intrusive wakeup and structured cancellation on `Drop`.
#[allow(clippy::struct_field_names)]
pub struct Group<M> {
  driver: WeakDriver,
  group_id: u32,
  head: u32,
  tail: u32,
  ready_head: u32,
  ready_tail: u32,
  len: u32,
  _ty: PhantomData<M>,
}

impl<M> Default for Group<M> {
  #[inline]
  fn default() -> Self {
    Self::new()
  }
}

impl<M> Group<M> {
  #[inline]
  pub const fn new() -> Self {
    Self {
      driver: WeakDriver::empty(),
      group_id: 0,
      head: NO_IDX,
      tail: NO_IDX,
      ready_head: NO_IDX,
      ready_tail: NO_IDX,
      len: 0,
      _ty: PhantomData,
    }
  }

  #[inline]
  pub const fn len(&self) -> usize {
    self.len as usize
  }

  #[inline]
  pub const fn is_empty(&self) -> bool {
    self.len == 0
  }

  fn push_local_ready(&mut self, d: &mut crate::driver::DriverInner, idx: u32) {
    if self.ready_head == NO_IDX {
      self.ready_head = idx;
      self.ready_tail = idx;
    } else {
      let prev_tail = self.ready_tail;
      self.ready_tail = idx;
      if let Some(tk) = d.tasks.slots.active_key(prev_tail)
        && let Some(ts) = d.tasks.slots.get_mut(tk)
        && let TaskFlavor::GroupChild { dirty_next, .. } = &mut ts.flavor
      {
        *dirty_next = idx;
      }
    }
  }

  fn unlink_child(&mut self, d: &mut crate::driver::DriverInner, idx: u32) {
    let (prev, next, parent, in_dirty) = {
      let Some(k) = d.tasks.slots.active_key(idx) else {
        return;
      };
      let Some(slot) = d.tasks.slots.get(k) else {
        return;
      };
      let TaskFlavor::GroupChild { prev, next, parent, in_dirty, .. } =
        slot.flavor
      else {
        return;
      };
      (prev, next, parent, in_dirty)
    };
    if prev == NO_IDX {
      self.head = next;
    } else if let Some(pk) = d.tasks.slots.active_key(prev)
      && let Some(ps) = d.tasks.slots.get_mut(pk)
      && let TaskFlavor::GroupChild { next: pnext, .. } = &mut ps.flavor
    {
      *pnext = next;
    }
    if next == NO_IDX {
      self.tail = prev;
    } else if let Some(nk) = d.tasks.slots.active_key(next)
      && let Some(ns) = d.tasks.slots.get_mut(nk)
      && let TaskFlavor::GroupChild { prev: nprev, .. } = &mut ns.flavor
    {
      *nprev = prev;
    }
    if in_dirty
      && !remove_from_dirty_list(
        &mut d.tasks.slots,
        &mut self.ready_head,
        &mut self.ready_tail,
        idx,
      )
      && let Some(ps) = d.tasks.slots.get(parent)
    {
      let (mut ph, mut pt) = (ps.child_dirty_head, ps.child_dirty_tail);
      if remove_from_dirty_list(&mut d.tasks.slots, &mut ph, &mut pt, idx)
        && let Some(pm) = d.tasks.slots.get_mut(parent)
      {
        pm.child_dirty_head = ph;
        pm.child_dirty_tail = pt;
      }
    }
  }
}

fn remove_from_dirty_list(
  slots: &mut crate::slab::SlotPool<crate::driver::tasks::TaskSlot>,
  head: &mut u32,
  tail: &mut u32,
  target: u32,
) -> bool {
  let mut prev = NO_IDX;
  let mut cur = *head;
  for _ in 0..slots.total_slots() {
    if cur == NO_IDX {
      break;
    }
    let next = slots
      .active_key(cur)
      .and_then(|k| slots.get(k))
      .and_then(|s| match s.flavor {
        TaskFlavor::GroupChild { dirty_next, .. } => Some(dirty_next),
        _ => None,
      })
      .unwrap_or(NO_IDX);
    if cur == target {
      if prev == NO_IDX {
        *head = next;
      } else if let Some(pk) = slots.active_key(prev)
        && let Some(ps) = slots.get_mut(pk)
        && let TaskFlavor::GroupChild { dirty_next, .. } = &mut ps.flavor
      {
        *dirty_next = next;
      }
      if next == NO_IDX {
        *tail = prev;
      }
      return true;
    }
    prev = cur;
    cur = next;
  }
  false
}

impl<M: OpModel + 'static> Group<M> {
  pub fn try_push(
    &mut self,
    cx: &mut Cx<'_>,
    model: M,
  ) -> core::result::Result<ChildId, Full<M>> {
    let mut d = cx.driver().borrow_mut();
    let parent_key = cx.task_key_in(&mut d);
    if self.group_id == 0 {
      self.group_id = d.next_group_id;
      d.next_group_id = d.next_group_id.wrapping_add(1).max(1);
      self.driver = WeakDriver::from_rc(cx.driver());
    }
    let alloc = d.alloc.clone();
    let Some((key, _)) = d.tasks.try_alloc() else {
      return Err(Full(model));
    };
    let idx = key.slot();
    let block = d.tasks.inline_block(idx);
    let Some(slot) = d.tasks.slots.get_mut(key) else { unreachable!() };
    // SAFETY: `key` exclusively owns `block`.
    let init_res = unsafe { slot.storage.init(model, block, &alloc) };
    let Ok(_) = init_res else {
      let Err((_, recovered)) = init_res else { unreachable!() };
      let _ = d.tasks.slots.try_remove(key);
      return Err(Full(recovered));
    };
    let prev = self.tail;
    slot.flavor = TaskFlavor::GroupChild {
      parent: parent_key,
      group_id: self.group_id,
      prev,
      next: NO_IDX,
      dirty_next: NO_IDX,
      in_dirty: true,
    };
    if prev == NO_IDX {
      self.head = idx;
    } else if let Some(pk) = d.tasks.slots.active_key(prev)
      && let Some(ps) = d.tasks.slots.get_mut(pk)
      && let TaskFlavor::GroupChild { next: pnext, .. } = &mut ps.flavor
    {
      *pnext = idx;
    }
    self.tail = idx;
    self.len = crate::sync_state::inc_group_len(self.len);
    self.push_local_ready(&mut d, idx);
    Ok(key)
  }

  pub fn push(&mut self, cx: &mut Cx<'_>, model: M) -> ChildId {
    self
      .try_push(cx, model)
      .unwrap_or_else(|_| panic!("Group::push exceeded Lio task capacity"))
  }

  pub fn cancel(&mut self, key: ChildId) -> bool {
    let Some(rc) = self.driver.upgrade() else {
      return false;
    };
    let detached = {
      let mut d = rc.borrow_mut();
      let belongs = matches!(
        d.tasks.slots.get(key).map(|s| &s.flavor),
        Some(TaskFlavor::GroupChild { group_id, .. }) if *group_id == self.group_id
      );
      if !belongs {
        return false;
      }
      self.unlink_child(&mut d, key.slot());
      self.len = crate::sync_state::dec_group_len(self.len);
      d.tasks.prepare_release(key)
    };
    if let Some((slot_idx, guard)) = detached {
      drop(guard);
      rc.borrow_mut().tasks.finish_release(slot_idx);
      let _ = drain_pending_wakers(&rc);
    }
    true
  }

  fn absorb_parent_dirty(&mut self, cx: &Cx<'_>) {
    let mut d = cx.driver().borrow_mut();
    let parent_key = cx.task_key_in(&mut d);
    let Some(pslot) = d.tasks.slots.get_mut(parent_key) else {
      return;
    };
    let mut cur = pslot.child_dirty_head;
    pslot.child_dirty_head = NO_IDX;
    pslot.child_dirty_tail = NO_IDX;
    let mut foreign_head = NO_IDX;
    let mut foreign_tail = NO_IDX;
    while cur != NO_IDX {
      let Some(ck) = d.tasks.slots.active_key(cur) else {
        break;
      };
      let (gid, next) = {
        let Some(cs) = d.tasks.slots.get_mut(ck) else {
          break;
        };
        let TaskFlavor::GroupChild { group_id, dirty_next, parent, .. } =
          &mut cs.flavor
        else {
          break;
        };
        *parent = parent_key;
        let next = *dirty_next;
        *dirty_next = NO_IDX;
        (*group_id, next)
      };
      if gid == self.group_id {
        self.push_local_ready(&mut d, cur);
      } else if foreign_tail == NO_IDX {
        foreign_head = cur;
        foreign_tail = cur;
      } else {
        if let Some(fk) = d.tasks.slots.active_key(foreign_tail)
          && let Some(fs) = d.tasks.slots.get_mut(fk)
          && let TaskFlavor::GroupChild { dirty_next, .. } = &mut fs.flavor
        {
          *dirty_next = cur;
        }
        foreign_tail = cur;
      }
      cur = next;
    }
    if let Some(pslot) = d.tasks.slots.get_mut(parent_key) {
      pslot.child_dirty_head = foreign_head;
      pslot.child_dirty_tail = foreign_tail;
    }
  }

  fn pop_ready_child(&mut self, cx: &Cx<'_>) -> Option<(SlabKey, *mut M)> {
    let mut d = cx.driver().borrow_mut();
    let parent_key = cx.task_key_in(&mut d);
    while self.ready_head != NO_IDX {
      let idx = self.ready_head;
      let Some(key) = d.tasks.slots.active_key(idx) else {
        self.ready_head = NO_IDX;
        self.ready_tail = NO_IDX;
        return None;
      };
      let block = d.tasks.inline_block(idx);
      let Some(slot) = d.tasks.slots.get_mut(key) else {
        self.ready_head = NO_IDX;
        self.ready_tail = NO_IDX;
        return None;
      };
      let TaskFlavor::GroupChild {
        group_id, dirty_next, in_dirty, parent, ..
      } = &mut slot.flavor
      else {
        self.ready_head = NO_IDX;
        self.ready_tail = NO_IDX;
        return None;
      };
      let next = *dirty_next;
      *dirty_next = NO_IDX;
      *in_dirty = false;
      *parent = parent_key;
      self.ready_head = next;
      if *group_id != self.group_id {
        continue;
      }
      slot.polling = true;
      let ptr = if size_of::<M>() == 0 {
        core::ptr::NonNull::<M>::dangling().as_ptr()
      } else {
        slot.storage.data_ptr(block).cast::<M>()
      };
      return Some((key, ptr));
    }
    None
  }
}

impl<M: OpModel + 'static> OpStream for Group<M> {
  type Item = M::Item;

  fn poll_next<'a>(&mut self, cx: Cx<'a>) -> Next<'a, Self::Item> {
    if self.len == 0 {
      return Next::End(cx);
    }
    self.absorb_parent_dirty(&cx);
    let max_polls = self.len;
    for _ in 0..max_polls {
      let Some((child_key, model_ptr)) = self.pop_ready_child(&cx) else {
        break;
      };
      let reset = ChildPollGuard { driver: cx.driver(), key: child_key };
      let child_slot = core::cell::Cell::new(Some(child_key));
      let child_cx =
        Cx::new_bound(cx.driver(), &child_slot, cx.now(), cx.alloc());
      // SAFETY: `slot.polling` grants exclusive access to `model_ptr` while
      // `DriverInner` is unborrowed.
      let step = unsafe { (*model_ptr).poll(child_cx) };
      drop(reset);
      if let Step::Done(item, _) = step {
        let detached = {
          let mut d = cx.driver().borrow_mut();
          self.unlink_child(&mut d, child_key.slot());
          self.len -= 1;
          d.tasks.prepare_release(child_key)
        };
        if let Some((sidx, guard)) = detached {
          drop(guard);
          cx.driver().borrow_mut().tasks.finish_release(sidx);
          let _ = drain_pending_wakers(cx.driver());
        }
        return Next::Item(item, cx);
      }
    }
    if self.len == 0 { Next::End(cx) } else { Next::Pending(cx.park()) }
  }
}

struct ChildPollGuard<'a> {
  driver: &'a AllocRc<RefCell<DriverInner>>,
  key: SlabKey,
}

impl Drop for ChildPollGuard<'_> {
  fn drop(&mut self) {
    if let Ok(mut d) = self.driver.try_borrow_mut()
      && let Some(slot) = d.tasks.slots.get_mut(self.key)
    {
      slot.polling = false;
    }
  }
}

impl<M: OpModel + 'static> SelectArm for &mut Group<M> {
  type Output = M::Item;

  fn poll_select(&mut self, cx: &mut Cx<'_>) -> ArmPoll<Self::Output> {
    if self.is_empty() {
      return ArmPoll::Disabled;
    }
    match self.poll_next(cx.reborrow()) {
      Next::Pending(_) => ArmPoll::Pending,
      Next::Item(item, _) => ArmPoll::Ready(item),
      Next::End(_) => ArmPoll::Disabled,
    }
  }
}

impl<M> Drop for Group<M> {
  fn drop(&mut self) {
    if self.len == 0 {
      return;
    }
    let Some(rc) = self.driver.upgrade() else {
      return;
    };
    for _ in 0..self.len {
      let detached = {
        let mut d = rc.borrow_mut();
        let idx = self.head;
        if idx == NO_IDX {
          break;
        }
        self.unlink_child(&mut d, idx);
        let Some(key) = d.tasks.slots.active_key(idx) else {
          continue;
        };
        d.tasks.prepare_release(key)
      };
      if let Some((slot_idx, guard)) = detached {
        drop(guard);
        rc.borrow_mut().tasks.finish_release(slot_idx);
      }
    }
    self.len = 0;
    let _ = drain_pending_wakers(&rc);
  }
}

impl<M> fmt::Debug for Group<M> {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.debug_struct("Group").field("len", &self.len).finish_non_exhaustive()
  }
}

pub struct Batch<B: Batchable> {
  inner: B::State,
}

#[inline]
pub fn batch<B: Batchable>(ops: B) -> Io<Batch<B>> {
  Io::new(Batch { inner: ops.into_batch_state() })
}

impl<B: Batchable> OpModel for Batch<B> {
  type Item = B::Output;

  #[inline]
  fn poll<'a>(&mut self, cx: Cx<'a>) -> Step<'a, Self::Item> {
    self.inner.poll_batch(cx)
  }
}

impl<S: 'static, Out> IntoLeaf for Leaf<S, Out> {
  type State = S;
  type Out = Out;

  #[inline]
  fn into_leaf(self) -> Self {
    self
  }
}

impl<L: IntoLeaf> IntoLeaf for Io<L, crate::model::Unbound> {
  type State = L::State;
  type Out = L::Out;

  #[inline]
  fn into_leaf(self) -> Leaf<L::State, L::Out> {
    self.into_model().into_leaf()
  }
}

impl<S: 'static, Out> BatchSlot<S, Out> {
  fn new(leaf: Leaf<S, Out>) -> Self {
    Self::Pending(leaf)
  }

  fn submit_in_group(
    &mut self,
    d: &mut crate::driver::DriverInner,
    parent: SlabKey,
    leader: &mut Option<SlabKey>,
    weak: &WeakDriver,
    fctx: &crate::model::FinishCtx<'_>,
  ) {
    let Self::Pending(leaf) = self else {
      return;
    };
    let candidate_leader = match *leader {
      Some(lk) => lk.slot(),
      None => d.ops.slots_peek_next(),
    };
    match leaf.try_submit_into_batch(d, parent, Link::None, candidate_leader) {
      SubmitStart::Parked => unreachable!("batch pre-checked op capacity"),
      SubmitStart::EarlyErr(err, s) => {
        let out = leaf.complete_early(err, s, fctx);
        *self = Self::Done(Some(out));
      }
      SubmitStart::Submitted { key, fixed_handle } => {
        let lk = *leader.get_or_insert(key);
        if let Some(lslot) = d.ops.slots.get_mut(lk) {
          lslot.batch_remaining += 1;
        }
        let Self::Pending(moved_leaf) =
          core::mem::replace(self, Self::Done(None))
        else {
          unreachable!()
        };
        *self = Self::Running {
          leaf: moved_leaf,
          ticket: Ticket::new(key, weak.clone()),
          fixed_handle,
        };
      }
    }
  }

  fn poll_slot(&mut self, cx: &mut Cx<'_>) -> bool {
    match self {
      Self::Pending(_) => false,
      Self::Done(_) => true,
      Self::Running { leaf, ticket, fixed_handle } => {
        match ticket.poll(cx.reborrow()) {
          Step::Pending(_) => false,
          Step::Done((cqe, s), _) => {
            let fctx = cx.finish_ctx();
            let out = leaf.complete_cqe(cqe, s, fixed_handle.take(), &fctx);
            *self = Self::Done(Some(out));
            true
          }
        }
      }
    }
  }

  fn take_out(&mut self) -> Out {
    let Self::Done(slot) = self else {
      unreachable!("BatchSlot::take_out before completion");
    };
    slot
      .take()
      .unwrap_or_else(|| unreachable!("BatchSlot output already taken"))
  }
}

macro_rules! impl_batch_tuple {
  ($count:expr, $(($idx:tt, $L:ident, $S:ident, $O:ident)),+) => {
    impl<$($L: IntoLeaf),+> Batchable for ($($L,)+) {
      type State = BatchTupleState<($(BatchSlot<$L::State, $L::Out>,)+)>;
      type Output = ($($L::Out,)+);

      fn into_batch_state(self) -> Self::State {
        BatchTupleState {
          started: false,
          leader: None,
          slots: ($(BatchSlot::new(self.$idx.into_leaf()),)+),
        }
      }
    }

    impl<$($S: 'static, $O),+> BatchPoll
      for BatchTupleState<($(BatchSlot<$S, $O>,)+)>
    {
      type Output = ($($O,)+);

      fn poll_batch<'a>(&mut self, mut cx: Cx<'a>) -> Step<'a, Self::Output> {
        if !self.started {
          let fctx = cx.finish_ctx();
          let weak = WeakDriver::from_rc(cx.driver());
          let mut d = cx.driver().borrow_mut();
          let task = cx.task_key_in(&mut d);
          if !d.ops.can_alloc($count) {
            d.tasks.push_op_waiter(task);
            drop(d);
            return Step::Pending(cx.park());
          }
          $(
            self.slots.$idx.submit_in_group(
              &mut d,
              task,
              &mut self.leader,
              &weak,
              &fctx,
            );
          )+
          self.started = true;
        }
        if let Some(lk) = self.leader {
          let pending = cx
            .driver()
            .borrow()
            .ops
            .slots
            .get(lk)
            .is_some_and(|s| s.batch_remaining > 0);
          if pending {
            return Step::Pending(cx.park());
          }
        }
        let mut all_done = true;
        $(
          all_done &= self.slots.$idx.poll_slot(&mut cx);
        )+
        if all_done {
          Step::Done(($(self.slots.$idx.take_out(),)+), cx)
        } else {
          Step::Pending(cx.park())
        }
      }
    }
  };
}

impl_batch_tuple!(2, (0, L0, S0, O0), (1, L1, S1, O1));
impl_batch_tuple!(3, (0, L0, S0, O0), (1, L1, S1, O1), (2, L2, S2, O2));
impl_batch_tuple!(
  4,
  (0, L0, S0, O0),
  (1, L1, S1, O1),
  (2, L2, S2, O2),
  (3, L3, S3, O3)
);
impl_batch_tuple!(
  5,
  (0, L0, S0, O0),
  (1, L1, S1, O1),
  (2, L2, S2, O2),
  (3, L3, S3, O3),
  (4, L4, S4, O4)
);
impl_batch_tuple!(
  6,
  (0, L0, S0, O0),
  (1, L1, S1, O1),
  (2, L2, S2, O2),
  (3, L3, S3, O3),
  (4, L4, S4, O4),
  (5, L5, S5, O5)
);
impl_batch_tuple!(
  7,
  (0, L0, S0, O0),
  (1, L1, S1, O1),
  (2, L2, S2, O2),
  (3, L3, S3, O3),
  (4, L4, S4, O4),
  (5, L5, S5, O5),
  (6, L6, S6, O6)
);
impl_batch_tuple!(
  8,
  (0, L0, S0, O0),
  (1, L1, S1, O1),
  (2, L2, S2, O2),
  (3, L3, S3, O3),
  (4, L4, S4, O4),
  (5, L5, S5, O5),
  (6, L6, S6, O6),
  (7, L7, S7, O7)
);

impl<L: IntoLeaf, A: Allocator> Batchable for Vec<L, A> {
  type State = BatchVecState<L, A>;
  type Output = Vec<L::Out, AllocHandle>;

  fn into_batch_state(self) -> Self::State {
    BatchVecState {
      pending: Some(self),
      started: false,
      leader: None,
      slots: None,
    }
  }
}

impl<L: IntoLeaf, A: Allocator> BatchVecState<L, A> {
  fn ensure_slots(
    &mut self,
    alloc: AllocHandle,
  ) -> &mut sealed::BatchSlotVec<L::State, L::Out> {
    if let Some(mut pending) = self.pending.take() {
      let mut slots = Vec::with_capacity_in(pending.len(), alloc);
      while let Some(item) = pending.pop() {
        slots.push(BatchSlot::new(item.into_leaf()));
      }
      slots.reverse();
      self.slots = Some(slots);
    }
    self.slots.as_mut().unwrap_or_else(|| unreachable!())
  }
}

impl<L: IntoLeaf, A: Allocator> BatchPoll for BatchVecState<L, A> {
  type Output = Vec<L::Out, AllocHandle>;

  fn poll_batch<'a>(&mut self, mut cx: Cx<'a>) -> Step<'a, Self::Output> {
    let alloc = cx.alloc();
    if self.slots.is_none() && self.pending.as_ref().is_some_and(Vec::is_empty)
    {
      self.pending = None;
      return Step::Done(Vec::new_in(alloc), cx);
    }
    if !self.started {
      let fctx = cx.finish_ctx();
      let weak = WeakDriver::from_rc(cx.driver());
      let mut d = cx.driver().borrow_mut();
      let task = cx.task_key_in(&mut d);
      self.ensure_slots(alloc.clone());
      let slots = self.slots.as_mut().unwrap_or_else(|| unreachable!());
      if !d.ops.can_alloc(slots.len()) {
        d.tasks.push_op_waiter(task);
        drop(d);
        return Step::Pending(cx.park());
      }
      for slot in slots {
        slot.submit_in_group(&mut d, task, &mut self.leader, &weak, &fctx);
      }
      self.started = true;
    }
    if let Some(lk) = self.leader {
      let pending = cx
        .driver()
        .borrow()
        .ops
        .slots
        .get(lk)
        .is_some_and(|s| s.batch_remaining > 0);
      if pending {
        return Step::Pending(cx.park());
      }
    }
    let slots = self.ensure_slots(alloc.clone());
    let mut all_done = true;
    for slot in slots.iter_mut() {
      if !slot.poll_slot(&mut cx) {
        all_done = false;
      }
    }
    if all_done {
      let mut out = Vec::with_capacity_in(slots.len(), alloc);
      for slot in slots.iter_mut() {
        out.push(slot.take_out());
      }
      Step::Done(out, cx)
    } else {
      Step::Pending(cx.park())
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::backend::Checked;
  use crate::backend::sys::{
    CapFlags, Caps, OpId, OpMask, ReadFlags, SockDomain, SockProto, SockType,
    SysOp,
  };
  use crate::backend::testing::ScriptedBackend;
  use crate::buf::{BufResult, InlineScratch, IoBufMut};
  use crate::chain::{ChainOp, chain};
  use crate::driver::Lio;
  use crate::error::{Error, ErrorKind, Result};
  use crate::handle::Handle;
  use crate::model::{BuildCtx, FinishCtx, HandleMode};
  use alloc_crate::vec;
  use alloc_crate::vec::Vec;
  use core::time::Duration;

  type VecReadLeaf =
    Leaf<(Handle, Vec<u8>, InlineScratch<1>), BufResult<usize, Vec<u8>>>;

  struct MockRead(VecReadLeaf);

  impl MockRead {
    fn new(fd: &Handle, cap: usize) -> Self {
      Self(Leaf::new(
        (fd.clone(), Vec::with_capacity(cap), InlineScratch::new()),
        |(h, b, scr), bctx: &BuildCtx<'_>| {
          let target = bctx.check_target(h)?;
          let bufs = b.fill_slices_mut(scr);
          Ok(SysOp::Read {
            fd: target,
            bufs,
            offset: None,
            flags: ReadFlags::empty(),
          })
        },
        |cqe, (_, mut b, _), _, _: &FinishCtx<'_>| {
          // SAFETY: the mock backend initialized `n` bytes in `b`.
          let res = cqe.result.inspect(|&n| unsafe { b.set_init(n) });
          (res, b)
        },
        HandleMode::None,
      ))
    }
  }

  impl OpModel for MockRead {
    type Item = BufResult<usize, Vec<u8>>;
    fn poll<'a>(&mut self, cx: Cx<'a>) -> Step<'a, Self::Item> {
      self.0.poll(cx)
    }
  }

  impl IntoLeaf for MockRead {
    type State = (Handle, Vec<u8>, InlineScratch<1>);
    type Out = BufResult<usize, Vec<u8>>;
    fn into_leaf(self) -> Leaf<Self::State, Self::Out> {
      self.0
    }
  }

  impl ChainOp for MockRead {
    const MASK: OpMask = OpMask::READ;
  }

  struct MockSocket(Leaf<(), Result<Handle>>);

  impl MockSocket {
    fn new() -> Self {
      Self(Leaf::new(
        (),
        |(), _| {
          Ok(SysOp::Socket {
            domain: SockDomain::IPV4,
            ty: SockType::STREAM,
            proto: SockProto::TCP,
          })
        },
        |cqe, (), fixed, fctx| {
          let raw = cqe.result?;
          Ok(match fixed {
            Some(h) => h,
            None => fctx.adopt_raw_handle(raw),
          })
        },
        HandleMode::CreateAutoFixed,
      ))
    }
  }

  impl IntoLeaf for MockSocket {
    type State = ();
    type Out = Result<Handle>;
    fn into_leaf(self) -> Leaf<(), Result<Handle>> {
      self.0
    }
  }

  impl ChainOp for MockSocket {
    const MASK: OpMask = OpMask::SOCKET;
  }

  #[test]
  fn join_and_non_destructive_select() {
    let backend = ScriptedBackend::new();
    let lio = Lio::new_with_backend(Checked::new(backend.clone()), 8).unwrap();
    let fd = Handle::stdin();

    let rx = join((MockRead::new(&fd, 4), MockRead::new(&fd, 4)))
      .with_lio(&lio)
      .send_local();
    assert_eq!(backend.in_flight(), [OpId(0), OpId(1)]);
    backend.complete_err(OpId(0), Error::new(ErrorKind::BrokenPipe));
    lio.try_run().unwrap();
    assert!(rx.try_recv().is_none());
    backend.complete_ok(OpId(1), 3);
    let ((r0, b0), (r1, b1)) = rx.recv().unwrap();
    assert_eq!(r0.unwrap_err().kind(), ErrorKind::BrokenPipe);
    assert_eq!(b0.capacity(), 4);
    assert_eq!(r1.unwrap(), 3);
    assert_eq!(b1.len(), 3);

    struct Duplex(Option<MockRead>, Option<MockRead>);
    impl OpModel for Duplex {
      type Item = (usize, bool);
      fn poll<'a>(&mut self, mut cx: Cx<'a>) -> Step<'a, Self::Item> {
        match crate::ready!(cx, select((&mut self.0, &mut self.1))) {
          Either::Left((r, _)) => {
            Step::Done((r.unwrap(), self.1.is_some()), cx)
          }
          Either::Right((r, _)) => {
            Step::Done((r.unwrap(), self.0.is_some()), cx)
          }
        }
      }
    }
    let d_rx = Io::on(
      Duplex(Some(MockRead::new(&fd, 4)), Some(MockRead::new(&fd, 4))),
      lio.clone(),
    )
    .send_local();
    let ids = backend.in_flight();
    assert_eq!(ids.len(), 2);
    backend.complete_ok(ids[1], 2);
    let (n, sibling_preserved) = d_rx.recv().unwrap();
    assert_eq!(n, 2);
    assert!(sibling_preserved);
    lio.run_timeout(Duration::from_millis(1)).unwrap();
  }

  #[test]
  fn group_intrusive_wakeups_and_structured_drop_cancel() {
    let backend = ScriptedBackend::new();
    let lio = Lio::new_with_backend(Checked::new(backend.clone()), 16).unwrap();

    struct Supervisor {
      group: Group<MockRead>,
      seeded: bool,
      collected: Vec<usize>,
    }
    impl OpModel for Supervisor {
      type Item = Vec<usize>;
      fn poll<'a>(&mut self, mut cx: Cx<'a>) -> Step<'a, Vec<usize>> {
        if !self.seeded {
          self.seeded = true;
          let fd = Handle::stdin();
          self.group.push(&mut cx, MockRead::new(&fd, 4));
          self.group.push(&mut cx, MockRead::new(&fd, 4));
          let k3 = self.group.push(&mut cx, MockRead::new(&fd, 4));
          let _ = self.group.poll_next(cx.reborrow());
          assert!(self.group.cancel(k3));
        }
        while let Some((res, _)) = crate::ready_next!(cx, self.group) {
          self.collected.push(res.unwrap());
          if self.collected.len() == 1 {
            return Step::Done(core::mem::take(&mut self.collected), cx);
          }
        }
        Step::Done(core::mem::take(&mut self.collected), cx)
      }
    }

    let rx = Io::on(
      Supervisor { group: Group::new(), seeded: false, collected: vec![] },
      lio.clone(),
    )
    .send_local();
    lio.try_run().unwrap();
    let active = backend.in_flight();
    assert_eq!(active.len(), 2);
    backend.complete_ok(active[1], 3);
    let out = rx.recv().unwrap();
    assert_eq!(out, [3]);
    assert_eq!(backend.cancelled().len(), 1);
    lio.run_timeout(Duration::from_millis(1)).unwrap();
  }

  #[test]
  fn batch_wakes_once_and_chain_native_and_fallback_match() {
    let backend = ScriptedBackend::new();
    let lio = Lio::new_with_backend(Checked::new(backend.clone()), 8).unwrap();
    let fd = Handle::stdin();

    let b_rx = batch((MockRead::new(&fd, 4), MockRead::new(&fd, 4)))
      .with_lio(&lio)
      .send_local();
    assert_eq!(backend.in_flight(), [OpId(0), OpId(1)]);
    backend.complete_ok(OpId(0), 1);
    lio.try_run().unwrap();
    assert!(b_rx.try_recv().is_none());
    backend.complete_ok(OpId(1), 2);
    let ((r0, _), (r1, _)) = b_rx.recv().unwrap();
    assert_eq!((r0.unwrap(), r1.unwrap()), (1, 2));

    let caps = Caps {
      flags: CapFlags::LINKED_SQES | CapFlags::FIXED_FILES,
      max_chain_len: 4,
      chain_ops: OpMask::SOCKET | OpMask::READ | OpMask::LINK_TIMEOUT,
      fixed_files: 2,
      ..Caps::NONE
    };
    let b_native = ScriptedBackend::auto(Ok(2)).with_caps(caps);
    let lio_n = Lio::new_with_backend(Checked::new(b_native), 8).unwrap();
    let c_op =
      chain().with_handle_in(lio_n.alloc(), MockSocket::new(), |sock, c| {
        c.push(MockRead::new(&sock, 4))
          .step_timeout(Duration::from_millis(20))
          .build()
      });
    let (s_res, (r_res, r_buf)) = lio_n.block_on(c_op).unwrap();
    let sock_h = s_res.unwrap();
    assert!(sock_h.is_fixed());
    assert_eq!(r_res.unwrap(), 2);
    assert_eq!(r_buf.len(), 2);
    drop(sock_h);
    lio_n.try_run().unwrap();

    let b_seq = ScriptedBackend::auto(Ok(3));
    let lio_s = Lio::new_with_backend(Checked::new(b_seq), 8).unwrap();
    let c_seq =
      chain().with_handle_in(lio_s.alloc(), MockSocket::new(), |sock, c| {
        c.push(MockRead::new(&sock, 4)).build()
      });
    let (s_res2, (r_res2, _)) = lio_s.block_on(c_seq).unwrap();
    assert!(!s_res2.unwrap().is_fixed());
    assert_eq!(r_res2.unwrap(), 3);
  }

  struct MockAccept(Leaf<(), Result<(Handle, u32)>>);

  impl MockAccept {
    fn new() -> Self {
      Self(Leaf::new(
        (),
        |(), _| {
          Ok(SysOp::Accept {
            fd: crate::handle::OpTarget::Os(crate::handle::RawHandle(3)),
            peer: None,
          })
        },
        |cqe, (), fixed, fctx| {
          let raw = cqe.result?;
          let h = fixed.unwrap_or_else(|| fctx.adopt_raw_handle(raw));
          Ok((h, 99))
        },
        HandleMode::CreateAutoFixed,
      ))
    }
  }

  impl IntoLeaf for MockAccept {
    type State = ();
    type Out = Result<(Handle, u32)>;
    fn into_leaf(self) -> Leaf<(), Self::Out> {
      self.0
    }
  }

  impl ChainOp for MockAccept {
    const MASK: OpMask = OpMask::ACCEPT;
  }

  struct MockRecvFrom(Leaf<(), (Result<usize>, [u8; 2], u16)>);

  impl MockRecvFrom {
    fn new() -> Self {
      Self(Leaf::new(
        (),
        |(), _| Ok(SysOp::Nop),
        |cqe, (), _, _| (cqe.result, [1, 2], 7),
        HandleMode::None,
      ))
    }
  }

  impl IntoLeaf for MockRecvFrom {
    type State = ();
    type Out = (Result<usize>, [u8; 2], u16);
    fn into_leaf(self) -> Leaf<(), Self::Out> {
      self.0
    }
  }

  impl ChainOp for MockRecvFrom {
    const MASK: OpMask = OpMask::NOP;
  }

  #[test]
  fn batch_vec_and_chain_sequential_abort_and_hard_links() {
    let backend = ScriptedBackend::new();
    let lio = Lio::new_with_backend(Checked::new(backend.clone()), 8).unwrap();
    let fd = Handle::stdin();

    let empty_out = lio.block_on(batch(Vec::<MockRead>::new())).unwrap();
    assert!(empty_out.is_empty());

    let bv_rx = join((
      batch(vec![MockRead::new(&fd, 4), MockRead::new(&fd, 4)]),
      MockRead::new(&fd, 4),
    ))
    .with_lio(&lio)
    .send_local();
    assert_eq!(backend.in_flight(), [OpId(0), OpId(1), OpId(2)]);
    backend.complete_ok(OpId(0), 2);
    backend.complete_ok(OpId(2), 1);
    lio.try_run().unwrap();
    assert!(bv_rx.try_recv().is_none());
    backend.complete_ok(OpId(1), 3);
    let (bv_out, (side_res, _)) = bv_rx.recv().unwrap();
    assert_eq!(side_res.unwrap(), 1);
    assert_eq!(bv_out[0].0.unwrap(), 2);
    assert_eq!(bv_out[1].0.unwrap(), 3);

    let seq_chain = chain()
      .with_handle_in(lio.alloc(), Io::new(MockAccept::new()), |accepted, c| {
        c.push(Io::new(MockRead::new(&accepted, 4)))
          .push(MockRecvFrom::new())
          .hard()
          .push(MockSocket::new())
          .build()
      })
      .with_lio(&lio)
      .send_local();
    backend.complete_ok(backend.in_flight()[0], 10);
    lio.try_run().unwrap();
    backend
      .complete_err(backend.in_flight()[0], Error::new(ErrorKind::BrokenPipe));
    lio.try_run().unwrap();
    backend.complete_ok(backend.in_flight()[0], 11);
    let (acc_r, (rd_r, _), (rf_r, _, tag), sock_r) = seq_chain.recv().unwrap();
    assert_eq!(acc_r.unwrap().1, 99);
    assert_eq!(rd_r.unwrap_err().kind(), ErrorKind::BrokenPipe);
    assert_eq!(rf_r.unwrap_err().kind(), ErrorKind::Cancelled);
    assert_eq!(tag, 7);
    assert!(sock_r.is_ok());
  }

  #[test]
  fn chain_sequential_outcomes_abort_soft_and_continue_hard() {
    let backend = ScriptedBackend::new();
    let lio = Lio::new_with_backend(Checked::new(backend.clone()), 8).unwrap();
    let fd = Handle::stdin();

    let ok_seq = chain()
      .push(MockRecvFrom::new())
      .push(MockRead::new(&fd, 2))
      .push(MockSocket::new())
      .build()
      .with_lio(&lio)
      .send_local();
    for _ in 0..3 {
      backend.complete_ok(backend.in_flight()[0], 1);
      lio.try_run().unwrap();
    }
    let ((r_a, _, _), (r_b, _), r_c) = ok_seq.recv().unwrap();
    assert!(r_a.is_ok());
    assert!(r_b.is_ok());
    assert!(r_c.is_ok());

    let fail_res_and_3tuple = chain()
      .push(MockSocket::new())
      .push(MockRead::new(&fd, 2))
      .hard()
      .push(MockRecvFrom::new())
      .push(MockSocket::new())
      .build()
      .with_lio(&lio)
      .send_local();
    backend
      .complete_err(backend.in_flight()[0], Error::new(ErrorKind::NotFound));
    lio.try_run().unwrap();
    backend
      .complete_err(backend.in_flight()[0], Error::new(ErrorKind::BrokenPipe));
    let (s_err, (rd_aborted, _), (rf_err, _, _), s2_aborted) =
      fail_res_and_3tuple.recv().unwrap();
    assert_eq!(s_err.unwrap_err().kind(), ErrorKind::NotFound);
    assert_eq!(rd_aborted.unwrap_err().kind(), ErrorKind::Cancelled);
    assert_eq!(rf_err.unwrap_err().kind(), ErrorKind::BrokenPipe);
    assert_eq!(s2_aborted.unwrap_err().kind(), ErrorKind::Cancelled);
  }

  #[test]
  fn chain_native_capability_gates_and_timeout_resolution() {
    let check_links = |caps: Caps,
                       op_cap: usize|
     -> Vec<crate::backend::sys::Link> {
      let b = ScriptedBackend::new().with_caps(caps);
      let lio = Lio::new_with_backend(Checked::new(b.clone()), op_cap).unwrap();
      let a = lio.alloc();
      let _t = chain()
        .with_handle_in(a.clone(), MockSocket::new(), |s1, c| {
          c.hard().with_handle_in(a, MockSocket::new(), |s2, c2| {
            c2.hard()
              .push(MockRead::new(&s1, 2))
              .step_timeout(Duration::from_millis(10))
              .push(MockRead::new(&s2, 2))
              .build()
          })
        })
        .with_lio(&lio)
        .when_done(|_| {});
      b.in_flight().into_iter().map(|id| b.op_meta(id).unwrap().link).collect()
    };

    let full_caps = Caps {
      flags: CapFlags::LINKED_SQES | CapFlags::FIXED_FILES,
      max_chain_len: 5,
      chain_ops: OpMask::SOCKET | OpMask::READ | OpMask::LINK_TIMEOUT,
      hard_only_chain_ops: OpMask::SOCKET,
      fixed_files: 2,
      ..Caps::NONE
    };
    assert_eq!(
      check_links(full_caps, 8),
      [
        crate::backend::sys::Link::Hard,
        crate::backend::sys::Link::Hard,
        crate::backend::sys::Link::Soft,
        crate::backend::sys::Link::Soft,
        crate::backend::sys::Link::None,
      ]
    );
    assert_eq!(
      check_links(Caps { flags: CapFlags::FIXED_FILES, ..full_caps }, 8).len(),
      1
    );
    assert_eq!(
      check_links(
        Caps { chain_ops: OpMask::SOCKET | OpMask::READ, ..full_caps },
        8
      )
      .len(),
      1
    );
    assert_eq!(
      check_links(
        Caps {
          hard_only_chain_ops: OpMask::SOCKET | OpMask::READ,
          ..full_caps
        },
        8
      )
      .len(),
      1
    );
    assert_eq!(check_links(Caps { max_chain_len: 4, ..full_caps }, 8).len(), 1);
    assert_eq!(check_links(full_caps, 4).len(), 1);
    assert_eq!(check_links(Caps { fixed_files: 1, ..full_caps }, 8).len(), 1);
    assert_eq!(
      check_links(Caps { flags: CapFlags::LINKED_SQES, ..full_caps }, 8).len(),
      1
    );
  }

  #[test]
  fn chain_native_link_timeout_maps_cancelled_op_to_timed_out() {
    let fd = Handle::stdin();
    let full_caps = Caps {
      flags: CapFlags::LINKED_SQES | CapFlags::FIXED_FILES,
      max_chain_len: 5,
      chain_ops: OpMask::SOCKET | OpMask::READ | OpMask::LINK_TIMEOUT,
      hard_only_chain_ops: OpMask::SOCKET,
      fixed_files: 2,
      ..Caps::NONE
    };
    let b_ht = ScriptedBackend::new().with_caps(full_caps);
    let lio_ht = Lio::new_with_backend(Checked::new(b_ht.clone()), 8).unwrap();
    let _t_ht = chain()
      .push(MockSocket::new())
      .hard()
      .step_timeout(Duration::from_millis(10))
      .push(MockRead::new(&fd, 2))
      .build()
      .with_lio(&lio_ht)
      .when_done(|_| {});
    assert_eq!(b_ht.in_flight().len(), 2);

    let b_last = ScriptedBackend::new().with_caps(full_caps);
    let lio_last =
      Lio::new_with_backend(Checked::new(b_last.clone()), 8).unwrap();
    let _t_last = chain()
      .push(MockRead::new(&fd, 2))
      .push(MockSocket::new())
      .build()
      .with_lio(&lio_last)
      .when_done(|_| {});
    assert_eq!(b_last.in_flight().len(), 2);

    let b = ScriptedBackend::new().with_caps(full_caps);
    let lio = Lio::new_with_backend(Checked::new(b.clone()), 8).unwrap();
    let rx = chain()
      .push(MockRead::new(&fd, 4))
      .hard()
      .push(MockRead::new(&fd, 4))
      .step_timeout(Duration::from_millis(10))
      .build()
      .with_lio(&lio)
      .send_local();
    assert_eq!(b.in_flight(), [OpId(0), OpId(1), OpId(2)]);
    b.complete_ok(OpId(0), 2);
    lio.try_run().unwrap();
    b.complete_err(OpId(1), Error::cancelled());
    b.complete_err(OpId(2), Error::timed_out());
    let ((r0, _), (r1, _)) = rx.recv().unwrap();
    assert_eq!(r0.unwrap(), 2);
    assert_eq!(r1.unwrap_err().kind(), ErrorKind::TimedOut);
  }

  #[test]
  fn group_len_capacity_cancel_middle_and_two_groups_in_one_task() {
    let cfg = crate::driver::LioConfig {
      op_capacity: 8,
      task_capacity: 2,
      growable_tasks: false,
    };
    let b_cap = ScriptedBackend::new();
    let lio_cap = Lio::new_with_config(
      Checked::new(b_cap),
      cfg,
      alloc_crate::alloc::Global,
    )
    .unwrap();

    struct CapProbe;
    impl OpModel for CapProbe {
      type Item = (bool, usize, alloc_crate::string::String);
      fn poll<'a>(&mut self, mut cx: Cx<'a>) -> Step<'a, Self::Item> {
        let mut g = Group::default();
        assert!(g.is_empty());
        assert_eq!(g.len(), 0);
        let fd = Handle::stdin();
        let _ = g.try_push(&mut cx, MockRead::new(&fd, 2)).unwrap();
        assert!(!g.is_empty());
        assert_eq!(g.len(), 1);
        let full = g.try_push(&mut cx, MockRead::new(&fd, 2)).is_err();
        let dbg = alloc_crate::format!("{g:?}");
        Step::Done((full, g.len(), dbg), cx)
      }
    }
    let (was_full, len1, dbg) = lio_cap.block_on(CapProbe).unwrap();
    assert!(was_full);
    assert_eq!(len1, 1);
    assert!(dbg.contains("Group"));
  }

  #[test]
  fn group_cancel_middle_and_two_groups_in_one_task() {
    let b = ScriptedBackend::new();
    let lio = Lio::new_with_backend(Checked::new(b.clone()), 16).unwrap();
    struct DualGroups {
      ga: Group<MockRead>,
      gb: Group<MockRead>,
      init: bool,
      sum: usize,
    }
    impl OpModel for DualGroups {
      type Item = usize;
      fn poll<'a>(&mut self, mut cx: Cx<'a>) -> Step<'a, usize> {
        if !self.init {
          self.init = true;
          let fd = Handle::stdin();
          let c0 = self.ga.push(&mut cx, MockRead::new(&fd, 4));
          let c1 = self.ga.push(&mut cx, MockRead::new(&fd, 4));
          let c2 = self.ga.push(&mut cx, MockRead::new(&fd, 4));
          let _ = (c0, c2);
          assert!(self.ga.cancel(c1));
          assert_eq!(self.ga.len(), 2);
          self.gb.push(&mut cx, MockRead::new(&fd, 4));
          self.gb.push(&mut cx, MockRead::new(&fd, 4));
          let _ = self.ga.poll_next(cx.reborrow());
          let _ = self.gb.poll_next(cx.reborrow());
        }
        while !self.ga.is_empty() || !self.gb.is_empty() {
          match crate::ready!(cx, select((&mut self.ga, &mut self.gb))) {
            Either::Left((r, _)) | Either::Right((r, _)) => {
              self.sum += r.unwrap();
            }
          }
        }
        assert_eq!(self.ga.len(), 0);
        assert_eq!(self.gb.len(), 0);
        Step::Done(self.sum, cx)
      }
    }
    let rx = Io::on(
      DualGroups { ga: Group::new(), gb: Group::new(), init: false, sum: 0 },
      lio,
    )
    .send_local();
    let ids = b.in_flight();
    assert_eq!(ids.len(), 4);
    b.complete_ok(ids[2], 1);
    b.complete_ok(ids[3], 2);
    b.complete_ok(ids[0], 3);
    b.complete_ok(ids[1], 4);
    assert_eq!(rx.recv().unwrap(), 10);
  }

  #[test]
  fn group_tail_cancel_updates_tail_before_reuse() {
    let b = ScriptedBackend::new();
    let lio = Lio::new_with_backend(Checked::new(b.clone()), 16).unwrap();

    struct TailDropCheck(Group<MockRead>, Group<MockRead>, bool);
    impl OpModel for TailDropCheck {
      type Item = ();
      fn poll<'a>(&mut self, mut cx: Cx<'a>) -> Step<'a, ()> {
        if !self.2 {
          self.2 = true;
          let fd = Handle::stdin();
          let _c0 = self.0.push(&mut cx, MockRead::new(&fd, 4));
          let tail = self.0.push(&mut cx, MockRead::new(&fd, 4));
          assert!(self.0.cancel(tail));
          let _steal_slot = self.1.push(&mut cx, MockRead::new(&fd, 4));
          let _c_after = self.0.push(&mut cx, MockRead::new(&fd, 4));
          let _ = self.0.poll_next(cx.reborrow());
        }
        Step::Pending(cx.park())
      }
    }
    let t_drop =
      Io::on(TailDropCheck(Group::new(), Group::new(), false), lio.clone())
        .when_done(|()| {});
    assert_eq!(b.in_flight().len(), 2);
    assert!(t_drop.cancel());
    assert_eq!(b.cancelled().len(), 2);
    b.complete_all(Err(Error::cancelled()));
    lio.try_run().unwrap();
  }

  #[test]
  fn group_parent_dirty_cancel_preserves_remaining_dirty_list() {
    let b = ScriptedBackend::new();
    let lio = Lio::new_with_backend(Checked::new(b.clone()), 16).unwrap();

    struct ParentDirtyCancel {
      ga: Group<MockRead>,
      gb: Group<MockRead>,
      seeded: bool,
      target: Option<ChildId>,
      sum: usize,
    }
    impl OpModel for ParentDirtyCancel {
      type Item = usize;
      fn poll<'a>(&mut self, mut cx: Cx<'a>) -> Step<'a, usize> {
        let fd = Handle::stdin();
        if !self.seeded {
          self.seeded = true;
          let t = self.ga.push(&mut cx, MockRead::new(&fd, 4));
          let _keep = self.ga.push(&mut cx, MockRead::new(&fd, 4));
          self.target = Some(t);
          let _ = self.ga.poll_next(cx.reborrow());
          return Step::Pending(cx.park());
        }
        if let Some(t) = self.target.take() {
          assert!(self.ga.cancel(t));
          self.gb.push(&mut cx, MockRead::new(&fd, 4));
          let _ = self.gb.poll_next(cx.reborrow());
        }
        while !self.ga.is_empty() || !self.gb.is_empty() {
          match crate::ready!(cx, select((&mut self.ga, &mut self.gb))) {
            Either::Left((r, _)) | Either::Right((r, _)) => {
              self.sum += r.unwrap();
            }
          }
        }
        Step::Done(self.sum, cx)
      }
    }
    let rx = Io::on(
      ParentDirtyCancel {
        ga: Group::new(),
        gb: Group::new(),
        seeded: false,
        target: None,
        sum: 0,
      },
      lio.clone(),
    )
    .send_local();
    let ids = b.in_flight();
    assert_eq!(ids.len(), 2);
    b.complete_ok(ids[0], 2);
    b.complete_ok(ids[1], 3);
    lio.try_run().unwrap();
    let rem = b.in_flight();
    assert_eq!(rem.len(), 1);
    b.complete_ok(rem[0], 4);
    assert_eq!(rx.recv().unwrap(), 7);
  }

  #[test]
  fn chain_native_first_step_early_err_honors_soft_links_and_frees_fixed_slot()
  {
    use crate::api;
    use crate::api::{FileMode, OpenFlags};
    use crate::handle::DirHandle;

    let full_caps = Caps {
      flags: CapFlags::LINKED_SQES | CapFlags::FIXED_FILES,
      max_chain_len: 4,
      chain_ops: OpMask::OPEN_AT | OpMask::READ | OpMask::LINK_TIMEOUT,
      fixed_files: 1,
      ..Caps::NONE
    };
    let b = ScriptedBackend::new().with_caps(full_caps);
    let lio = Lio::new_with_backend(Checked::new(b.clone()), 8).unwrap();
    let a = lio.alloc();
    let cwd = DirHandle::cwd();
    let mode = FileMode::from_octal(0o644).unwrap();

    let rx0 = chain()
      .with_handle_in(
        a.clone(),
        api::openat(&cwd, "bad\0path", OpenFlags::READ, mode),
        |h, c| c.push(api::read(&h, [0u8; 4])).build(),
      )
      .with_lio(&lio)
      .send_local();
    assert!(b.in_flight().is_empty());
    let (r_open0, (r_read0, _)) = rx0.try_recv().unwrap();
    assert_eq!(r_open0.unwrap_err().kind(), ErrorKind::InvalidInput);
    assert_eq!(r_read0.unwrap_err().kind(), ErrorKind::Cancelled);

    let _t = chain()
      .with_handle_in(
        a,
        api::openat(&cwd, "still_native", OpenFlags::READ, mode),
        |h, c| c.push(api::read(&h, [0u8; 4])).build(),
      )
      .with_lio(&lio)
      .when_done(|_| {});
    assert_eq!(b.in_flight().len(), 2);
  }

  #[test]
  fn chain_native_later_step_early_err_rolls_back_to_sequential() {
    use crate::api;
    use crate::api::{FileMode, OpenFlags};
    use crate::handle::DirHandle;

    let full_caps = Caps {
      flags: CapFlags::LINKED_SQES | CapFlags::FIXED_FILES,
      max_chain_len: 4,
      chain_ops: OpMask::OPEN_AT | OpMask::READ | OpMask::LINK_TIMEOUT,
      fixed_files: 1,
      ..Caps::NONE
    };
    let b = ScriptedBackend::new().with_caps(full_caps);
    let lio = Lio::new_with_backend(Checked::new(b.clone()), 8).unwrap();
    let a = lio.alloc();
    let cwd = DirHandle::cwd();
    let mode = FileMode::from_octal(0o644).unwrap();

    let rx1 = chain()
      .with_handle_in(
        a.clone(),
        api::openat(&cwd, "ok", OpenFlags::READ, mode),
        |_h, c| {
          c.step_timeout(Duration::from_millis(10))
            .push(api::openat(&cwd, "bad\0step", OpenFlags::READ, mode))
            .build()
        },
      )
      .with_lio(&lio)
      .send_local();
    let ids = b.in_flight();
    assert_eq!(ids.len(), 2);
    assert_eq!(
      b.op_meta(ids[0]).unwrap().link,
      crate::backend::sys::Link::Soft
    );
    assert_eq!(
      b.op_meta(ids[1]).unwrap().link,
      crate::backend::sys::Link::None
    );
    b.complete_err(ids[0], Error::new(ErrorKind::NotFound));
    b.complete_err(ids[1], Error::cancelled());
    lio.try_run().unwrap();
    let (r_open1, r_open2) = rx1.try_recv().unwrap();
    assert_eq!(r_open1.unwrap_err().kind(), ErrorKind::NotFound);
    assert_eq!(r_open2.unwrap_err().kind(), ErrorKind::Cancelled);

    let rx1b = chain()
      .with_handle_in(
        a,
        api::openat(&cwd, "ok2", OpenFlags::READ, mode),
        |_h, c| {
          c.push(api::openat(&cwd, "bad\0step2", OpenFlags::READ, mode)).build()
        },
      )
      .with_lio(&lio)
      .send_local();
    let ids1b = b.in_flight();
    assert_eq!(ids1b.len(), 1);
    assert_eq!(
      b.op_meta(ids1b[0]).unwrap().link,
      crate::backend::sys::Link::None
    );
    b.complete_ok(ids1b[0], 7);
    lio.try_run().unwrap();
    let (r_ok2, r_bad2) = rx1b.try_recv().unwrap();
    assert!(r_ok2.is_ok());
    assert_eq!(r_bad2.unwrap_err().kind(), ErrorKind::InvalidInput);
  }

  #[test]
  fn chain_resolved_open_at_runs_in_chain() {
    use crate::api;
    use crate::api::{CPath, FileMode, OpenFlags};
    use crate::handle::DirHandle;

    let b = ScriptedBackend::new();
    let lio = Lio::new_with_backend(Checked::new(b.clone()), 8).unwrap();
    let open = api::ops::OpenAt::new(
      Ok(DirHandle::cwd()),
      Ok(CPath::from_static(c"dir")),
      Ok(OpenFlags::READ | OpenFlags::DIRECTORY),
      FileMode::empty(),
    );
    let rx =
      chain().push(open).push(api::nop()).build().with_lio(&lio).send_local();
    let ids = b.in_flight();
    assert_eq!(ids.len(), 1);
    b.complete_ok(ids[0], 9);
    lio.try_run().unwrap();
    let ids2 = b.in_flight();
    assert_eq!(ids2.len(), 1);
    b.complete_ok(ids2[0], 0);
    lio.try_run().unwrap();
    let (r_open, r_nop) = rx.try_recv().unwrap();
    assert!(r_open.is_ok());
    assert!(r_nop.is_ok());
  }

  #[test]
  fn chain_native_drains_deferred_fixed_closes_before_prechecking_capacity() {
    use crate::api;
    use crate::api::{FileMode, OpenFlags};
    use crate::handle::{DirHandle, Handle};
    use crate::model::{Cx, Io, OpModel, Step};

    struct DropThenChain<C> {
      open: Option<Io<api::ops::OpenAt<&'static str>>>,
      chain: C,
      started_chain: bool,
    }

    impl<C: OpModel<Item = (crate::Result<()>, crate::Result<()>)>> OpModel
      for DropThenChain<C>
    {
      type Item = (crate::Result<()>, crate::Result<()>);

      fn poll<'a>(&mut self, mut cx: Cx<'a>) -> Step<'a, Self::Item> {
        if !self.started_chain {
          let open = self.open.as_mut().unwrap();
          let h: Handle = match open.poll(cx.reborrow()) {
            Step::Pending(_) => return Step::Pending(cx.park()),
            Step::Done(res, _) => res.unwrap(),
          };
          self.open = None;
          drop(h);
          self.started_chain = true;
        }
        self.chain.poll(cx)
      }
    }

    let caps = Caps {
      flags: CapFlags::LINKED_SQES | CapFlags::FIXED_FILES,
      max_chain_len: 4,
      chain_ops: OpMask::NOP,
      fixed_files: 1,
      ..Caps::NONE
    };
    let b = ScriptedBackend::new().with_caps(caps);
    let lio = Lio::new_with_backend(Checked::new(b.clone()), 2).unwrap();
    let mode = FileMode::from_octal(0o644).unwrap();
    let model = DropThenChain {
      open: Some(api::openat(&DirHandle::cwd(), "f", OpenFlags::READ, mode)),
      chain: chain().push(api::nop()).push(api::nop()).build().into_model(),
      started_chain: false,
    };
    let rx = Io::new(model).with_lio(&lio).send_local();

    let open_ids = b.in_flight();
    assert_eq!(open_ids.len(), 1);
    b.complete_ok(open_ids[0], 0);
    lio.try_run().unwrap();

    let close_ids = b.in_flight();
    assert_eq!(close_ids.len(), 1);
    b.complete_ok(close_ids[0], 0);
    lio.try_run().unwrap();

    let chain_ids = b.in_flight();
    assert_eq!(chain_ids.len(), 2);
    b.complete_ok(chain_ids[0], 0);
    b.complete_ok(chain_ids[1], 0);
    lio.try_run().unwrap();

    let (r1, r2) = rx.try_recv().unwrap();
    assert!(r1.is_ok());
    assert!(r2.is_ok());
  }
}

#[cfg(kani)]
mod kani_proofs {
  use crate::sync_state::{dec_group_len, inc_group_len};

  #[kani::proof]
  fn sync_group_child_count_roundtrip() {
    let initial: u32 = kani::any();
    kani::assume(initial < u32::MAX);
    let after_inc = inc_group_len(initial);
    assert_eq!(after_inc, initial + 1);
    let after_dec = dec_group_len(after_inc);
    assert_eq!(after_dec, initial);
  }
}
