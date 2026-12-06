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

use crate::alloc::AllocRc;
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
  use super::*;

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

  pub struct BatchVecState<S: 'static, Out> {
    pub(super) started: bool,
    pub(super) leader: Option<SlabKey>,
    pub(super) slots: Vec<BatchSlot<S, Out>>,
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
          if !self.$idx.poll_arm(&mut cx) {
            all_done = false;
          }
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
    if self.ready_tail == NO_IDX {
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
    let (prev, next) = {
      let Some(k) = d.tasks.slots.active_key(idx) else {
        return;
      };
      let Some(slot) = d.tasks.slots.get(k) else {
        return;
      };
      let TaskFlavor::GroupChild { prev, next, .. } = slot.flavor else {
        return;
      };
      (prev, next)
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
  }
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
    if !d.tasks.has_unreserved_slot() && !d.tasks.is_growable() {
      return Err(Full(model));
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
    self.len += 1;
    self.push_local_ready(&mut d, idx);
    Ok(key)
  }

  pub fn push(&mut self, cx: &mut Cx<'_>, model: M) -> ChildId {
    match self.try_push(cx, model) {
      Ok(key) => key,
      Err(_) => panic!("Group::push exceeded Lio task capacity"),
    }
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
      self.len -= 1;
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
      } else {
        if foreign_tail == NO_IDX {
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
      if next == NO_IDX {
        self.ready_tail = NO_IDX;
      }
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
    let max_polls = (self.len as usize).saturating_mul(4).max(1);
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
    if self.len == 0 {
      Next::End(cx)
    } else {
      let parent_key = cx.task_key();
      let has_more_ready = {
        let d = cx.driver().borrow();
        let parent_dirty = d
          .tasks
          .slots
          .get(parent_key)
          .is_some_and(|s| s.child_dirty_head != NO_IDX);
        self.ready_head != NO_IDX || parent_dirty
      };
      let mut cx = cx;
      if has_more_ready {
        cx.waker().wake();
      }
      Next::Pending(cx.park())
    }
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
    loop {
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
    f.debug_struct("Group").field("len", &self.len).finish()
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

impl<L: IntoLeaf> IntoLeaf for Io<L, crate::model::DefaultDriver> {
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
          if !self.slots.$idx.poll_slot(&mut cx) {
            all_done = false;
          }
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
  type State = BatchVecState<L::State, L::Out>;
  type Output = Vec<L::Out>;

  fn into_batch_state(mut self) -> Self::State {
    let mut slots = Vec::with_capacity(self.len());
    while let Some(item) = self.pop() {
      slots.push(BatchSlot::new(item.into_leaf()));
    }
    slots.reverse();
    BatchVecState { started: false, leader: None, slots }
  }
}

impl<S: 'static, Out> BatchPoll for BatchVecState<S, Out> {
  type Output = Vec<Out>;

  fn poll_batch<'a>(&mut self, mut cx: Cx<'a>) -> Step<'a, Self::Output> {
    if self.slots.is_empty() {
      return Step::Done(Vec::new(), cx);
    }
    if !self.started {
      let fctx = cx.finish_ctx();
      let weak = WeakDriver::from_rc(cx.driver());
      let mut d = cx.driver().borrow_mut();
      let task = cx.task_key_in(&mut d);
      if !d.ops.can_alloc(self.slots.len()) {
        d.tasks.push_op_waiter(task);
        drop(d);
        return Step::Pending(cx.park());
      }
      for slot in &mut self.slots {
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
    let mut all_done = true;
    for slot in &mut self.slots {
      if !slot.poll_slot(&mut cx) {
        all_done = false;
      }
    }
    if all_done {
      let mut out = Vec::with_capacity(self.slots.len());
      for slot in &mut self.slots {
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
        (fd.clone(), Vec::with_capacity(cap), InlineScratch::default()),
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
    let c_op = chain().with_handle(MockSocket::new(), |sock, c| {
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
    let c_seq = chain().with_handle(MockSocket::new(), |sock, c| {
      c.push(MockRead::new(&sock, 4)).build()
    });
    let (s_res2, (r_res2, _)) = lio_s.block_on(c_seq).unwrap();
    assert!(!s_res2.unwrap().is_fixed());
    assert_eq!(r_res2.unwrap(), 3);
  }
}
