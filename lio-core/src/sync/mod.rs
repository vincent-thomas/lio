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
