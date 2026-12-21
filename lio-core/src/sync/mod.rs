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

#[cfg(feature = "alloc")]
use alloc_crate::vec::Vec;
#[cfg(feature = "alloc")]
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
  #[cfg(feature = "alloc")]
  use super::{AllocHandle, Allocator, Vec};
  use super::{Cx, Handle, Leaf, OpModel, SlabKey, Step, WeakDriver};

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
      finish: crate::model::LeafFinishFn<S, Out>,
      key: SlabKey,
      fixed_handle: Option<Handle>,
    },
    Done(Option<Out>),
  }

  pub trait AbandonSlots {
    fn abandon_all(&mut self, d: &mut crate::driver::DriverInner);
  }

  pub struct BatchTupleState<T: AbandonSlots> {
    pub(super) started: bool,
    pub(super) leader: Option<SlabKey>,
    pub(super) driver: Option<WeakDriver>,
    pub(super) slots: T,
  }

  impl<T: AbandonSlots> Drop for BatchTupleState<T> {
    fn drop(&mut self) {
      if let Some(weak) = self.driver.take()
        && let Some(rc) = weak.upgrade()
      {
        let has_wakers = {
          let mut d = rc.borrow_mut();
          self.slots.abandon_all(&mut d);
          !d.tasks.pending_wakers.is_empty()
        };
        if has_wakers {
          let _ = crate::driver::drain_pending_wakers(&rc);
        }
      }
    }
  }

  #[cfg(feature = "alloc")]
  pub(super) type BatchSlotVec<S, Out> = Vec<BatchSlot<S, Out>, AllocHandle>;

  #[cfg(feature = "alloc")]
  pub struct BatchVecState<L: IntoLeaf, A: Allocator> {
    pub(super) pending: Option<Vec<L, A>>,
    pub(super) started: bool,
    pub(super) leader: Option<SlabKey>,
    pub(super) driver: Option<WeakDriver>,
    pub(super) slots: Option<BatchSlotVec<L::State, L::Out>>,
  }

  #[cfg(feature = "alloc")]
  impl<L: IntoLeaf, A: Allocator> Drop for BatchVecState<L, A> {
    fn drop(&mut self) {
      if let Some(weak) = self.driver.take()
        && let Some(slots) = self.slots.as_mut()
        && let Some(rc) = weak.upgrade()
      {
        let has_wakers = {
          let mut d = rc.borrow_mut();
          for slot in slots.iter_mut() {
            slot.abandon_in(&mut d);
          }
          !d.tasks.pending_wakers.is_empty()
        };
        if has_wakers {
          let _ = crate::driver::drain_pending_wakers(&rc);
        }
      }
    }
  }

  pub trait BatchPoll {
    type Output;

    fn poll_batch<'a>(&mut self, cx: Cx<'a>) -> Step<'a, Self::Output>;
  }
}

#[cfg(feature = "alloc")]
use sealed::BatchVecState;
pub(crate) use sealed::IntoLeaf;
use sealed::{
  ArmPoll, BatchPoll, BatchSlot, BatchTupleState, Batchable, JoinArm, JoinPoll,
  Joinable, SelectArm, SelectPoll,
};

mod batch;
mod group;
mod join;
mod select;

#[cfg(test)]
mod tests;

pub use batch::{Batch, batch};
pub use group::{ChildId, Group};
pub use join::{Join, join};
pub use select::{
  Branch3, Branch4, Branch5, Branch6, Branch7, Branch8, Either, Select,
  StreamSelect, select, select_stream,
};
