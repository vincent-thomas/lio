#[allow(clippy::wildcard_imports)]
use super::*;

pub use crate::slab::SlabKey as ChildId;

#[allow(clippy::struct_field_names)]
pub struct Group<M> {
  driver: WeakDriver,
  last_parent: Option<SlabKey>,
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
      last_parent: None,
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
    let prev_tail = self.ready_tail;
    if self.ready_head == NO_IDX {
      self.ready_head = idx;
      self.ready_tail = idx;
    } else {
      self.ready_tail = idx;
      if let Some(tk) = d.tasks.slots.active_key(prev_tail)
        && let Some(ts) = d.tasks.slots.get_mut(tk)
        && let TaskFlavor::GroupChild { dirty_next, .. } = &mut ts.flavor
      {
        *dirty_next = idx;
      }
    }
    if let Some(ck) = d.tasks.slots.active_key(idx)
      && let Some(cs) = d.tasks.slots.get_mut(ck)
      && let TaskFlavor::GroupChild {
        dirty_prev, dirty_next, dirty_list, ..
      } = &mut cs.flavor
    {
      *dirty_prev = prev_tail;
      *dirty_next = NO_IDX;
      *dirty_list = crate::driver::tasks::DirtyList::LocalReady;
    }
  }

  fn unlink_child(&mut self, d: &mut crate::driver::DriverInner, idx: u32) {
    let (prev, next, parent, dirty_prev, dirty_next, dirty_list) = {
      let Some(k) = d.tasks.slots.active_key(idx) else {
        return;
      };
      let Some(slot) = d.tasks.slots.get_mut(k) else {
        return;
      };
      let TaskFlavor::GroupChild {
        prev,
        next,
        parent,
        dirty_prev,
        dirty_next,
        dirty_list,
        ..
      } = &mut slot.flavor
      else {
        return;
      };
      let res = (*prev, *next, *parent, *dirty_prev, *dirty_next, *dirty_list);
      *dirty_prev = NO_IDX;
      *dirty_next = NO_IDX;
      *dirty_list = crate::driver::tasks::DirtyList::None;
      res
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
    match dirty_list {
      crate::driver::tasks::DirtyList::None => {}
      crate::driver::tasks::DirtyList::LocalReady => {
        unlink_dirty_node(
          &mut d.tasks.slots,
          &mut self.ready_head,
          &mut self.ready_tail,
          dirty_prev,
          dirty_next,
        );
      }
      crate::driver::tasks::DirtyList::ParentDirty => {
        unlink_parent_dirty(&mut d.tasks.slots, parent, dirty_prev, dirty_next);
      }
    }
  }
}

fn unlink_parent_dirty(
  slots: &mut crate::slab::SlotPool<crate::driver::tasks::TaskSlot>,
  parent: SlabKey,
  prev: u32,
  next: u32,
) {
  if let Some(ps) = slots.get(parent) {
    let (mut ph, mut pt) = (ps.child_dirty_head, ps.child_dirty_tail);
    unlink_dirty_node(slots, &mut ph, &mut pt, prev, next);
    if let Some(pm) = slots.get_mut(parent) {
      pm.child_dirty_head = ph;
      pm.child_dirty_tail = pt;
    }
  }
}

fn unlink_dirty_node(
  slots: &mut crate::slab::SlotPool<crate::driver::tasks::TaskSlot>,
  head: &mut u32,
  tail: &mut u32,
  prev: u32,
  next: u32,
) {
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
  } else if let Some(nk) = slots.active_key(next)
    && let Some(ns) = slots.get_mut(nk)
    && let TaskFlavor::GroupChild { dirty_prev, .. } = &mut ns.flavor
  {
    *dirty_prev = prev;
  }
}

impl<M: OpModel + 'static> Group<M> {
  #[cfg_attr(feature = "hotpath", hotpath::measure)]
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
    } else {
      assert!(
        self.driver.is_same(cx.driver()),
        "Group used with a different Lio driver"
      );
    }
    let alloc = d.alloc.clone();
    let Some((key, block, slot)) = d.tasks.try_alloc_with_block() else {
      return Err(Full(model));
    };
    let idx = key.slot();
    // SAFETY: `key` exclusively owns `block`.
    let init_res = unsafe { slot.storage.init(model, block, &alloc) };
    let Ok(_) = init_res else {
      let Err((_, recovered)) = init_res else { unreachable!() };
      let _ = d.tasks.slots.try_remove(key);
      return Err(Full(recovered));
    };
    let prev = self.tail;
    let prev_ready_tail = self.ready_tail;
    slot.flavor = TaskFlavor::GroupChild {
      parent: parent_key,
      group_id: self.group_id,
      prev,
      next: NO_IDX,
      dirty_prev: prev_ready_tail,
      dirty_next: NO_IDX,
      dirty_list: crate::driver::tasks::DirtyList::LocalReady,
    };
    if prev == NO_IDX {
      self.head = idx;
    } else if let Some((_, ps)) = d.tasks.slots.get_mut_by_slot(prev)
      && let TaskFlavor::GroupChild { next: pnext, .. } = &mut ps.flavor
    {
      *pnext = idx;
    }
    self.tail = idx;
    if prev_ready_tail == NO_IDX {
      self.ready_head = idx;
    } else if let Some((_, ts)) = d.tasks.slots.get_mut_by_slot(prev_ready_tail)
      && let TaskFlavor::GroupChild { dirty_next, .. } = &mut ts.flavor
    {
      *dirty_next = idx;
    }
    self.ready_tail = idx;
    if self.len == 0 {
      self.last_parent = Some(parent_key);
    } else if self.last_parent != Some(parent_key) {
      self.last_parent = None;
    }
    self.len = crate::sync_state::inc_group_len(self.len);
    Ok(key)
  }

  pub fn push(&mut self, cx: &mut Cx<'_>, model: M) -> ChildId {
    self
      .try_push(cx, model)
      .unwrap_or_else(|_| panic!("Group::push exceeded Lio task capacity"))
  }

  #[cfg_attr(feature = "hotpath", hotpath::measure)]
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
      let has_wakers = {
        let mut d = rc.borrow_mut();
        d.tasks.finish_release(slot_idx);
        !d.tasks.pending_wakers.is_empty()
      };
      if has_wakers {
        let _ = drain_pending_wakers(&rc);
      }
    }
    true
  }

  fn rebind_parent_if_needed(
    &mut self,
    d: &mut crate::driver::DriverInner,
    parent_key: SlabKey,
  ) {
    if self.last_parent == Some(parent_key) {
      return;
    }
    self.last_parent = Some(parent_key);
    let mut cur = self.head;
    while cur != NO_IDX {
      let Some(ck) = d.tasks.slots.active_key(cur) else {
        break;
      };
      let (next, old_dirty) = {
        let Some(cs) = d.tasks.slots.get_mut(ck) else {
          break;
        };
        let TaskFlavor::GroupChild {
          parent,
          next,
          dirty_prev,
          dirty_next,
          dirty_list,
          ..
        } = &mut cs.flavor
        else {
          break;
        };
        let old_parent = *parent;
        *parent = parent_key;
        let old_dirty = if crate::sync_state::should_rescue_parent_dirty(
          matches!(*dirty_list, crate::driver::tasks::DirtyList::ParentDirty),
          old_parent.as_u64(),
          parent_key.as_u64(),
        ) {
          let dp = *dirty_prev;
          let dn = *dirty_next;
          *dirty_prev = NO_IDX;
          *dirty_next = NO_IDX;
          *dirty_list = crate::driver::tasks::DirtyList::None;
          Some((old_parent, dp, dn))
        } else {
          None
        };
        (*next, old_dirty)
      };
      if let Some((old_parent, dp, dn)) = old_dirty {
        unlink_parent_dirty(&mut d.tasks.slots, old_parent, dp, dn);
        self.push_local_ready(d, cur);
      }
      cur = next;
    }
  }

  fn absorb_parent_dirty(&mut self, cx: &Cx<'_>) {
    assert!(
      self.driver.is_same(cx.driver()),
      "Group polled on a different Lio driver"
    );
    let mut d = cx.driver().borrow_mut();
    let parent_key = cx.task_key_in(&mut d);
    self.rebind_parent_if_needed(&mut d, parent_key);
    let Some(pslot) = d.tasks.slots.get_mut(parent_key) else {
      return;
    };
    let mut cur = pslot.child_dirty_head;
    if cur == NO_IDX {
      return;
    }
    pslot.child_dirty_head = NO_IDX;
    pslot.child_dirty_tail = NO_IDX;
    let mut foreign_head = NO_IDX;
    let mut foreign_tail = NO_IDX;
    while cur != NO_IDX {
      let Some((ck, cs)) = d.tasks.slots.get_mut_by_slot(cur) else {
        break;
      };
      let TaskFlavor::GroupChild {
        group_id,
        dirty_prev,
        dirty_next,
        parent,
        ..
      } = &mut cs.flavor
      else {
        break;
      };
      *parent = parent_key;
      let next = *dirty_next;
      *dirty_prev = NO_IDX;
      *dirty_next = NO_IDX;
      let gid = *group_id;
      if gid == self.group_id {
        self.push_local_ready(&mut d, cur);
      } else if foreign_tail == NO_IDX {
        foreign_head = cur;
        foreign_tail = cur;
      } else {
        let prev_foreign = foreign_tail;
        if let Some((_, fs)) = d.tasks.slots.get_mut_by_slot(prev_foreign)
          && let TaskFlavor::GroupChild { dirty_next, .. } = &mut fs.flavor
        {
          *dirty_next = cur;
        }
        if let Some(cs) = d.tasks.slots.get_mut(ck)
          && let TaskFlavor::GroupChild { dirty_prev, .. } = &mut cs.flavor
        {
          *dirty_prev = prev_foreign;
        }
        foreign_tail = cur;
      }
      cur = next;
    }
    if foreign_head != NO_IDX
      && let Some(pslot) = d.tasks.slots.get_mut(parent_key)
    {
      pslot.child_dirty_head = foreign_head;
      pslot.child_dirty_tail = foreign_tail;
    }
  }

  fn pop_ready_child(&mut self, cx: &Cx<'_>) -> Option<(SlabKey, *mut M)> {
    assert!(
      self.driver.is_same(cx.driver()),
      "Group polled on a different Lio driver"
    );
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
        group_id,
        dirty_prev,
        dirty_next,
        dirty_list,
        parent,
        ..
      } = &mut slot.flavor
      else {
        self.ready_head = NO_IDX;
        self.ready_tail = NO_IDX;
        return None;
      };
      let next = *dirty_next;
      *dirty_prev = NO_IDX;
      *dirty_next = NO_IDX;
      *dirty_list = crate::driver::tasks::DirtyList::None;
      *parent = parent_key;
      self.ready_head = next;
      if next == NO_IDX {
        self.ready_tail = NO_IDX;
      }
      let gid = *group_id;
      let ptr = if size_of::<M>() == 0 {
        core::ptr::NonNull::<M>::dangling().as_ptr()
      } else {
        slot.storage.data_ptr(block).cast::<M>()
      };
      let matched = gid == self.group_id;
      if matched {
        slot.polling = true;
      }
      if next != NO_IDX
        && let Some(nk) = d.tasks.slots.active_key(next)
        && let Some(ns) = d.tasks.slots.get_mut(nk)
        && let TaskFlavor::GroupChild { dirty_prev, .. } = &mut ns.flavor
      {
        *dirty_prev = NO_IDX;
      }
      if !matched {
        continue;
      }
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
      let reset =
        ChildPollGuard { driver: cx.driver(), key: child_key, armed: true };
      let child_slot = core::cell::Cell::new(Some(child_key));
      let child_cx =
        Cx::new_bound(cx.driver(), &child_slot, cx.now(), cx.alloc_ref());
      // SAFETY: `slot.polling` grants exclusive access to `model_ptr` while
      // `DriverInner` is unborrowed.
      let step = unsafe { (*model_ptr).poll(child_cx) };
      if let Step::Done(item, _) = step {
        reset.disarm();
        let detached = {
          let mut d = cx.driver().borrow_mut();
          if let Some(slot) = d.tasks.slots.get_mut(child_key) {
            slot.polling = false;
          }
          self.unlink_child(&mut d, child_key.slot());
          self.len = crate::sync_state::dec_group_len(self.len);
          d.tasks.prepare_release(child_key)
        };
        if let Some((sidx, guard)) = detached {
          drop(guard);
          let has_wakers = {
            let mut d = cx.driver().borrow_mut();
            d.tasks.finish_release(sidx);
            !d.tasks.pending_wakers.is_empty()
          };
          if has_wakers {
            let _ = drain_pending_wakers(cx.driver());
          }
        }
        return Next::Item(item, cx);
      }
      drop(reset);
    }
    if self.len == 0 { Next::End(cx) } else { Next::Pending(cx.park()) }
  }
}

struct ChildPollGuard<'a> {
  driver: &'a AllocRc<RefCell<DriverInner>>,
  key: SlabKey,
  armed: bool,
}

impl ChildPollGuard<'_> {
  #[inline]
  fn disarm(mut self) {
    self.armed = false;
  }
}

impl Drop for ChildPollGuard<'_> {
  fn drop(&mut self) {
    if self.armed
      && let Ok(mut d) = self.driver.try_borrow_mut()
      && let Some(slot) = d.tasks.slots.get_mut(self.key)
    {
      slot.polling = false;
    }
  }
}

impl<M: OpModel + 'static> SelectArm for &mut Group<M> {
  type Output = M::Item;

  #[cfg_attr(feature = "hotpath", hotpath::measure)]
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

fn detach_next_for_drop(
  d: &mut crate::driver::DriverInner,
  cur: &mut u32,
) -> Option<(u32, crate::driver::tasks::DetachedTaskDrop)> {
  let idx = *cur;
  let Some((key, slot)) = d.tasks.slots.get_mut_by_slot(idx) else {
    *cur = NO_IDX;
    return None;
  };
  let TaskFlavor::GroupChild {
    next,
    parent,
    dirty_prev,
    dirty_next,
    dirty_list,
    ..
  } = &mut slot.flavor
  else {
    *cur = NO_IDX;
    return None;
  };
  let next = *next;
  let parent_unlink =
    if *dirty_list == crate::driver::tasks::DirtyList::ParentDirty {
      Some((*parent, *dirty_prev, *dirty_next))
    } else {
      None
    };
  *dirty_prev = NO_IDX;
  *dirty_next = NO_IDX;
  *dirty_list = crate::driver::tasks::DirtyList::None;
  *cur = next;
  if let Some((parent, dprev, dnext)) = parent_unlink {
    unlink_parent_dirty(&mut d.tasks.slots, parent, dprev, dnext);
  }
  d.tasks.prepare_release(key)
}

impl<M> Drop for Group<M> {
  #[cfg_attr(feature = "hotpath", hotpath::measure)]
  fn drop(&mut self) {
    if self.len == 0 {
      return;
    }
    let Some(rc) = self.driver.upgrade() else {
      return;
    };
    let mut cur = self.head;
    let mut remaining = self.len;
    self.head = NO_IDX;
    self.tail = NO_IDX;
    self.ready_head = NO_IDX;
    self.ready_tail = NO_IDX;
    self.len = 0;

    let has_wakers = if core::mem::needs_drop::<M>() {
      let mut prev_sidx: Option<u32> = None;
      while cur != NO_IDX && remaining > 0 {
        remaining -= 1;
        let detached = {
          let mut d = rc.borrow_mut();
          if let Some(sidx) = prev_sidx.take() {
            d.tasks.finish_release(sidx);
          }
          detach_next_for_drop(&mut d, &mut cur)
        };
        if let Some((slot_idx, guard)) = detached {
          drop(guard);
          prev_sidx = Some(slot_idx);
        }
      }
      let mut d = rc.borrow_mut();
      if let Some(sidx) = prev_sidx {
        d.tasks.finish_release(sidx);
      }
      !d.tasks.pending_wakers.is_empty()
    } else {
      let mut d = rc.borrow_mut();
      while cur != NO_IDX && remaining > 0 {
        remaining -= 1;
        if let Some((slot_idx, guard)) = detach_next_for_drop(&mut d, &mut cur)
        {
          drop(guard);
          d.tasks.finish_release(slot_idx);
        }
      }
      !d.tasks.pending_wakers.is_empty()
    };
    if has_wakers {
      let _ = drain_pending_wakers(&rc);
    }
  }
}

impl<M> fmt::Debug for Group<M> {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.debug_struct("Group").field("len", &self.len).finish_non_exhaustive()
  }
}
