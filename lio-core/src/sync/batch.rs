#[allow(clippy::wildcard_imports)]
use super::*;

pub struct Batch<B: Batchable> {
  inner: B::State,
}

#[inline]
#[cfg_attr(feature = "hotpath", hotpath::measure)]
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

  pub(super) fn abandon_in(&mut self, d: &mut crate::driver::DriverInner) {
    if let Self::Running { key, .. } = self {
      let k = *key;
      *self = Self::Done(None);
      d.abandon_op(k);
    }
  }

  fn submit_in_group(
    &mut self,
    d: &mut crate::driver::DriverInner,
    parent: SlabKey,
    leader: &mut Option<SlabKey>,
    submitted: &mut u32,
    alloc: &AllocHandle,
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
        let fctx = crate::model::FinishCtx::from_ref(d, alloc);
        let out = leaf.complete_early(err, s, &fctx);
        *self = Self::Done(Some(out));
      }
      SubmitStart::Submitted { key, fixed_handle } => {
        let _ = leader.get_or_insert(key);
        *submitted += 1;
        let finish = leaf.finish_fn();
        *self = Self::Running { finish, key, fixed_handle };
      }
    }
  }

  fn poll_slot_in(
    &mut self,
    d: &mut crate::driver::DriverInner,
    task: SlabKey,
    alloc: &AllocHandle,
  ) -> bool {
    match self {
      Self::Pending(leaf) => {
        match leaf.try_submit_into_batch(d, task, Link::None, NO_IDX) {
          SubmitStart::Parked => false,
          SubmitStart::EarlyErr(err, s) => {
            let fctx = crate::model::FinishCtx::from_ref(d, alloc);
            let out = leaf.complete_early(err, s, &fctx);
            *self = Self::Done(Some(out));
            true
          }
          SubmitStart::Submitted { key, fixed_handle } => {
            let finish = leaf.finish_fn();
            *self = Self::Running { finish, key, fixed_handle };
            false
          }
        }
      }
      Self::Done(_) => true,
      Self::Running { finish, key, fixed_handle } => {
        match Ticket::<S>::poll_key_in(*key, d, task) {
          None => false,
          Some((cqe, s)) => {
            let f = *finish;
            let fh = fixed_handle.take();
            let fctx = crate::model::FinishCtx::from_ref(d, alloc);
            let out = f(cqe, s, fh, &fctx);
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
    impl<$($S: 'static, $O),+> sealed::AbandonSlots
      for ($(BatchSlot<$S, $O>,)+)
    {
      fn abandon_all(&mut self, d: &mut crate::driver::DriverInner) {
        $(self.$idx.abandon_in(d);)+
      }
    }

    impl<$($L: IntoLeaf),+> Batchable for ($($L,)+) {
      type State = BatchTupleState<($(BatchSlot<$L::State, $L::Out>,)+)>;
      type Output = ($($L::Out,)+);

      #[cfg_attr(feature = "hotpath", hotpath::measure)]
  fn into_batch_state(self) -> Self::State {
        BatchTupleState {
          started: false,
          leader: None,
          driver: None,
          slots: ($(BatchSlot::new(self.$idx.into_leaf()),)+),
        }
      }
    }

    impl<$($S: 'static, $O),+> BatchPoll
      for BatchTupleState<($(BatchSlot<$S, $O>,)+)>
    {
      type Output = ($($O,)+);

      #[cfg_attr(feature = "hotpath", hotpath::measure)]
  fn poll_batch<'a>(&mut self, cx: Cx<'a>) -> Step<'a, Self::Output> {
        let alloc = cx.alloc_ref();
        let (all_done, has_wakers) = {
          let mut d = cx.driver().borrow_mut();
          let task = cx.task_key_in(&mut d);
          if !self.started {
            self.driver = Some(WeakDriver::from_rc(cx.driver()));
            d.drain_deferred();
            if $count <= d.ops.slots.max_capacity() {
              if !d.ops.can_alloc($count) {
                d.tasks.push_op_waiter(task);
                drop(d);
                return Step::Pending(cx.park());
              }
              let mut submitted = 0u32;
              $(
                self.slots.$idx.submit_in_group(
                  &mut d,
                  task,
                  &mut self.leader,
                  &mut submitted,
                  alloc,
                );
              )+
              if let Some(lk) = self.leader
                && let Some(lslot) = d.ops.slots.get_mut(lk)
              {
                lslot.batch_remaining += submitted;
              }
            }
            self.started = true;
          }
          if let Some(lk) = self.leader
            && let Some(lslot) = d.ops.slots.get_mut(lk)
            && lslot.batch_remaining > 0
          {
            lslot.parent_task = task;
            drop(d);
            return Step::Pending(cx.park());
          }
          let mut all_done = true;
          $(
            all_done &= self.slots.$idx.poll_slot_in(&mut d, task, alloc);
          )+
          (all_done, !d.tasks.pending_wakers.is_empty())
        };
        if has_wakers {
          let _ = crate::driver::drain_pending_wakers(cx.driver());
        }
        if all_done {
          self.driver = None;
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

  #[cfg_attr(feature = "hotpath", hotpath::measure)]
  fn into_batch_state(self) -> Self::State {
    BatchVecState {
      pending: Some(self),
      started: false,
      leader: None,
      driver: None,
      slots: None,
    }
  }
}

impl<L: IntoLeaf, A: Allocator> BatchVecState<L, A> {
  fn ensure_slots(&mut self, alloc: &AllocHandle) {
    if let Some(pending) = self.pending.take() {
      let mut slots = Vec::with_capacity_in(pending.len(), alloc.clone());
      for item in pending {
        slots.push(BatchSlot::new(item.into_leaf()));
      }
      self.slots = Some(slots);
    }
  }

  fn take_outputs(&mut self, alloc: &AllocHandle) -> Vec<L::Out, AllocHandle> {
    let slots = self.slots.as_mut().unwrap_or_else(|| unreachable!());
    let mut out = Vec::with_capacity_in(slots.len(), alloc.clone());
    for slot in slots.iter_mut() {
      out.push(slot.take_out());
    }
    out
  }
}

impl<L: IntoLeaf, A: Allocator> BatchPoll for BatchVecState<L, A> {
  type Output = Vec<L::Out, AllocHandle>;

  #[cfg_attr(feature = "hotpath", hotpath::measure)]
  fn poll_batch<'a>(&mut self, cx: Cx<'a>) -> Step<'a, Self::Output> {
    let alloc = cx.alloc_ref();
    if self.slots.is_none() && self.pending.as_ref().is_some_and(Vec::is_empty)
    {
      self.pending = None;
      return Step::Done(Vec::new_in(alloc.clone()), cx);
    }
    let (all_done, has_wakers) = {
      let mut d = cx.driver().borrow_mut();
      let task = cx.task_key_in(&mut d);
      if !self.started {
        d.drain_deferred();
        let len = self.pending.as_ref().map_or(0, Vec::len);
        if len <= d.ops.slots.max_capacity() {
          if !d.ops.can_alloc(len) {
            d.tasks.push_op_waiter(task);
            drop(d);
            return Step::Pending(cx.park());
          }
          self.driver = Some(WeakDriver::from_rc(cx.driver()));
          self.ensure_slots(alloc);
          let slots = self.slots.as_mut().unwrap_or_else(|| unreachable!());
          let mut submitted = 0u32;
          for slot in slots.iter_mut() {
            slot.submit_in_group(
              &mut d,
              task,
              &mut self.leader,
              &mut submitted,
              alloc,
            );
          }
          if let Some(lk) = self.leader
            && let Some(lslot) = d.ops.slots.get_mut(lk)
          {
            lslot.batch_remaining += submitted;
          }
        } else {
          self.driver = Some(WeakDriver::from_rc(cx.driver()));
          self.ensure_slots(alloc);
        }
        self.started = true;
      }
      if let Some(lk) = self.leader
        && let Some(lslot) = d.ops.slots.get_mut(lk)
        && lslot.batch_remaining > 0
      {
        lslot.parent_task = task;
        drop(d);
        return Step::Pending(cx.park());
      }
      let slots = self.slots.as_mut().unwrap_or_else(|| unreachable!());
      let mut all_done = true;
      for slot in slots.iter_mut() {
        if !slot.poll_slot_in(&mut d, task, alloc) {
          all_done = false;
        }
      }
      (all_done, !d.tasks.pending_wakers.is_empty())
    };
    if has_wakers {
      let _ = crate::driver::drain_pending_wakers(cx.driver());
    }
    if all_done {
      self.driver = None;
      Step::Done(self.take_outputs(alloc), cx)
    } else {
      Step::Pending(cx.park())
    }
  }
}
