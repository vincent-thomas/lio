use alloc_crate::boxed::Box;
use alloc_crate::vec::Vec;
use core::alloc::AllocError;
use core::fmt;

#[cfg(verus_keep_ghost)]
use vstd::prelude::*;

use crate::alloc::{
  AllocHandle, try_box_in, try_vec_resize_with, try_vec_with_capacity_in,
};

#[cfg_attr(verus_keep_ghost, verifier::external_body)]
#[cfg_attr(verus_keep_ghost, verifier::reject_recursive_types(T))]
pub struct AllocBox<T> {
  inner: Box<T, AllocHandle>,
}

#[cfg_attr(verus_keep_ghost, verifier::external)]
impl<T: fmt::Debug> fmt::Debug for AllocBox<T> {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    self.inner.fmt(f)
  }
}

#[allow(dead_code)]
#[cfg_attr(verus_keep_ghost, verus_verify)]
impl<T> AllocBox<T> {
  #[cfg_attr(verus_keep_ghost, verifier::external_body)]
  #[inline]
  pub(crate) fn try_new_in(
    value: T,
    alloc: AllocHandle,
  ) -> Result<Self, AllocError> {
    Ok(Self { inner: try_box_in(value, alloc)? })
  }

  #[cfg_attr(verus_keep_ghost, verifier::external_body)]
  #[inline]
  pub(crate) fn get(&self) -> &T {
    &self.inner
  }

  #[cfg_attr(verus_keep_ghost, verifier::external)]
  #[inline]
  pub(crate) fn get_mut(&mut self) -> &mut T {
    &mut self.inner
  }
}

#[cfg_attr(verus_keep_ghost, verifier::external_body)]
#[cfg_attr(verus_keep_ghost, verifier::reject_recursive_types(T))]
pub struct AllocVec<T> {
  inner: Vec<T, AllocHandle>,
}

#[cfg_attr(verus_keep_ghost, verifier::external)]
impl<T: fmt::Debug> fmt::Debug for AllocVec<T> {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    self.inner.fmt(f)
  }
}

#[cfg_attr(verus_keep_ghost, verifier::external)]
impl<T> core::ops::Index<usize> for AllocVec<T> {
  type Output = T;

  #[inline]
  fn index(&self, index: usize) -> &Self::Output {
    &self.inner[index]
  }
}

#[cfg_attr(verus_keep_ghost, verifier::external)]
impl<T> core::ops::IndexMut<usize> for AllocVec<T> {
  #[inline]
  fn index_mut(&mut self, index: usize) -> &mut Self::Output {
    &mut self.inner[index]
  }
}

#[cfg_attr(verus_keep_ghost, verus_verify)]
impl<T: Clone> AllocVec<T> {
  #[cfg_attr(verus_keep_ghost, verifier::external_body)]
  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(
      ensures
        final(self)@.len() == new_len,
    )
  )]
  #[inline]
  pub(crate) fn resize(&mut self, new_len: usize, value: T) {
    self.inner.resize(new_len, value);
  }
}

#[cfg(verus_keep_ghost)]
verus! {
impl<T> View for AllocVec<T> {
  type V = Seq<T>;

  uninterp spec fn view(&self) -> Seq<T>;
}
}

#[allow(dead_code)]
#[cfg_attr(verus_keep_ghost, verus_verify)]
impl<T> AllocVec<T> {
  #[cfg_attr(verus_keep_ghost, verifier::external_body)]
  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
      ensures
        ret@.len() == 0,
    )
  )]
  #[inline]
  pub(crate) fn new_in(alloc: AllocHandle) -> Self {
    Self { inner: Vec::new_in(alloc) }
  }

  #[cfg_attr(verus_keep_ghost, verifier::external_body)]
  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
      ensures
        match ret {
          Ok(v) => v@.len() == 0,
          Err(_) => true,
        },
    )
  )]
  #[inline]
  pub(crate) fn try_with_capacity_in(
    capacity: usize,
    alloc: AllocHandle,
  ) -> Result<Self, AllocError> {
    Ok(Self { inner: try_vec_with_capacity_in(capacity, alloc)? })
  }

  #[cfg_attr(verus_keep_ghost, verifier::external_body)]
  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
      ensures
        ret == self@.len(),
    )
  )]
  #[inline]
  pub(crate) fn len(&self) -> usize {
    self.inner.len()
  }

  #[cfg_attr(verus_keep_ghost, verifier::external_body)]
  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
      ensures
        ret == (self@.len() == 0),
    )
  )]
  #[inline]
  pub(crate) fn is_empty(&self) -> bool {
    self.inner.is_empty()
  }

  #[cfg_attr(verus_keep_ghost, verifier::external_body)]
  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(
      ensures
        final(self)@ == old(self)@.push(value),
    )
  )]
  #[inline]
  pub(crate) fn push(&mut self, value: T) {
    self.inner.push(value);
  }

  #[cfg_attr(verus_keep_ghost, verifier::external_body)]
  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
      ensures
        old(self)@.len() == 0 ==> ret.is_none() && final(self)@ == old(self)@,
        old(self)@.len() > 0 ==> ret == Some(old(self)@.last())
          && final(self)@ == old(self)@.drop_last(),
    )
  )]
  #[inline]
  pub(crate) fn pop(&mut self) -> Option<T> {
    self.inner.pop()
  }

  #[cfg_attr(verus_keep_ghost, verifier::external_body)]
  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
      requires
        index < self@.len(),
      ensures
        *ret == self@[index as int],
    )
  )]
  #[inline]
  pub(crate) fn get(&self, index: usize) -> &T {
    &self.inner[index]
  }

  #[cfg_attr(verus_keep_ghost, verifier::external)]
  #[inline]
  pub(crate) fn get_mut(&mut self, index: usize) -> &mut T {
    &mut self.inner[index]
  }

  #[cfg_attr(verus_keep_ghost, verifier::external)]
  #[inline]
  pub(crate) fn as_slice(&self) -> &[T] {
    self.inner.as_slice()
  }

  #[cfg_attr(verus_keep_ghost, verifier::external)]
  #[inline]
  pub(crate) fn as_mut_slice(&mut self) -> &mut [T] {
    self.inner.as_mut_slice()
  }

  #[cfg_attr(verus_keep_ghost, verifier::external_body)]
  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(
      requires
        index < old(self)@.len(),
      ensures
        final(self)@ == old(self)@.update(index as int, value),
    )
  )]
  #[inline]
  pub(crate) fn set(&mut self, index: usize, value: T) {
    self.inner[index] = value;
  }

  #[cfg_attr(verus_keep_ghost, verifier::external_body)]
  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
      requires
        index < old(self)@.len(),
      ensures
        ret == old(self)@[index as int],
        final(self)@ == old(self)@.update(index as int, value),
    )
  )]
  #[inline]
  pub(crate) fn replace(&mut self, index: usize, value: T) -> T {
    core::mem::replace(&mut self.inner[index], value)
  }

  #[cfg_attr(verus_keep_ghost, verifier::external_body)]
  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(
      ensures
        final(self)@.len() == 0,
    )
  )]
  #[inline]
  pub(crate) fn clear(&mut self) {
    self.inner.clear();
  }

  #[cfg_attr(verus_keep_ghost, verifier::external_body)]
  #[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
      ensures
        match ret {
          Ok(()) => final(self)@.len() == new_len,
          Err(_) => final(self)@ == old(self)@,
        },
    )
  )]
  #[inline]
  pub(crate) fn try_resize_with(
    &mut self,
    new_len: usize,
    mut f: impl FnMut() -> T,
  ) -> Result<(), AllocError> {
    try_vec_resize_with(&mut self.inner, new_len, || Ok(f()))
  }
}

#[cfg(kani)]
mod kani_proofs {
  use super::*;

  #[kani::proof]
  #[kani::unwind(6)]
  fn alloc_vec_push_get_set_replace_pop() {
    let mut v = AllocVec::<u64>::new_in(crate::alloc::test_alloc());
    assert!(v.is_empty());
    let a: u64 = kani::any();
    let b: u64 = kani::any();
    v.push(a);
    assert_eq!(v.len(), 1);
    assert_eq!(*v.get(0), a);
    let prev = v.replace(0, b);
    assert_eq!(prev, a);
    assert_eq!(*v.get(0), b);
    assert_eq!(v.pop(), Some(b));
    assert!(v.is_empty());
  }
}
