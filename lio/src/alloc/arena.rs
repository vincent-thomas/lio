//! Bump arena backed by [`AllocHandle`].
//!
//! Chunks are stored strictly via raw pointers (`NonNull<ChunkHeader>` /
//! `NonNull<u8>`) so sequential allocations through `&mut Arena` never
//! invalidate raw pointers into earlier allocations in the same arena.

use core::alloc::{AllocError, Allocator, Layout};
use core::fmt;
use core::ptr::NonNull;

use super::{AllocHandle, dangling_ptr, oom};

/// Default byte size for the first chunk allocated by an [`Arena`].
const INITIAL_CHUNK_SIZE: usize = 512;

struct ChunkHeader {
  prev: Option<NonNull<ChunkHeader>>,
  layout: Layout,
  data: NonNull<u8>,
}

/// Fast bump-allocation arena backed by any [`Allocator`].
///
/// Memory allocated from an `Arena` is freed in bulk when [`Arena::reset`] or
/// `Drop` runs. Allocated values' destructors are not run by the arena.
pub struct Arena {
  alloc: AllocHandle,
  chunk: Option<NonNull<ChunkHeader>>,
  cursor: NonNull<u8>,
  end: NonNull<u8>,
  allocated_bytes: usize,
}

impl Default for Arena {
  #[inline]
  fn default() -> Self {
    Self::new()
  }
}

impl Arena {
  /// Creates an empty arena backed by [`Global`](alloc_crate::alloc::Global).
  ///
  /// Does not allocate until the first non-zero-sized allocation.
  #[inline]
  pub fn new() -> Self {
    Self::with_handle(AllocHandle::global())
  }

  /// Creates an empty arena backed by a custom [`Allocator`].
  ///
  /// # Errors
  ///
  /// Returns [`AllocError`] if allocating the internal allocator handle fails.
  pub fn new_in<A: Allocator + 'static>(alloc: A) -> Result<Self, AllocError> {
    Ok(Self::with_handle(AllocHandle::new(alloc)?))
  }

  /// Creates an empty arena backed by an existing [`AllocHandle`].
  #[inline]
  pub(crate) fn with_handle(alloc: AllocHandle) -> Self {
    let dangling = NonNull::dangling();
    Self {
      alloc,
      chunk: None,
      cursor: dangling,
      end: dangling,
      allocated_bytes: 0,
    }
  }

  /// Resets the arena for reuse.
  ///
  /// Retains the active (largest) chunk, frees any overflow chunks, and resets
  /// the bump cursor to the start of the active chunk.
  #[inline]
  pub fn reset(&mut self) {
    let Some(head) = self.chunk else {
      return;
    };
    // SAFETY: `head` points to a live `ChunkHeader` allocated by `self.alloc`.
    // Accessing fields via raw pointer avoids creating a reference over the
    // chunk's data region.
    unsafe {
      let p = head.as_ptr();
      self.cursor = (*p).data;
      if let Some(prev) = (*p).prev.take() {
        self.free_overflow(prev, (*p).layout.size());
      }
    }
  }

  #[cold]
  #[inline(never)]
  unsafe fn free_overflow(
    &mut self,
    mut cur: NonNull<ChunkHeader>,
    head_size: usize,
  ) {
    loop {
      // SAFETY: each chunk in the chain was allocated by `self.alloc` with its
      // stored `layout`.
      let prev = unsafe {
        let prev = (*cur.as_ptr()).prev;
        let layout = (*cur.as_ptr()).layout;
        self.alloc.deallocate(cur.cast::<u8>(), layout);
        prev
      };
      match prev {
        Some(next) => cur = next,
        None => break,
      }
    }
    self.allocated_bytes = head_size;
  }

  /// Allocates `val` in the arena and returns a mutable reference to it.
  ///
  /// # Panics
  ///
  /// Panics if the backing allocator fails to provide memory.
  #[inline]
  pub fn alloc<T>(&mut self, val: T) -> &mut T {
    let ptr = self.alloc_layout(Layout::new::<T>()).cast::<T>();
    // SAFETY: `ptr` is properly aligned and valid for writes of `T`.
    unsafe {
      ptr.as_ptr().write(val);
      &mut *ptr.as_ptr()
    }
  }

  /// Allocates space for `T`, initializes it with `f`, and returns a mutable
  /// reference to it.
  ///
  /// # Panics
  ///
  /// Panics if the backing allocator fails to provide memory.
  #[inline]
  pub fn alloc_with<F, T>(&mut self, f: F) -> &mut T
  where
    F: FnOnce() -> T,
  {
    let ptr = self.alloc_layout(Layout::new::<T>()).cast::<T>();
    // SAFETY: `ptr` is properly aligned and valid for writes of `T`.
    unsafe {
      ptr.as_ptr().write(f());
      &mut *ptr.as_ptr()
    }
  }

  /// Allocates uninitialized memory with the given `layout`.
  ///
  /// # Panics
  ///
  /// Panics if the backing allocator fails to provide memory.
  #[inline]
  pub fn alloc_layout(&mut self, layout: Layout) -> NonNull<u8> {
    match self.try_alloc_layout(layout) {
      Ok(ptr) => ptr,
      Err(AllocError) => oom(layout),
    }
  }

  /// Attempts to allocate uninitialized memory with the given `layout`.
  ///
  /// # Errors
  ///
  /// Returns [`AllocError`] if the backing allocator cannot satisfy the
  /// request or if the chunk layout overflows.
  #[inline]
  pub fn try_alloc_layout(
    &mut self,
    layout: Layout,
  ) -> Result<NonNull<u8>, AllocError> {
    if layout.size() == 0 {
      return Ok(dangling_ptr(layout.align()));
    }
    // SAFETY: either `self.chunk` is `Some` and `cursor <= end` point within
    // the same chunk, or `self.chunk` is `None` and `cursor == end` (in which
    // case `offset_from_unsigned` is defined and returns 0).
    let avail =
      unsafe { self.end.as_ptr().offset_from_unsigned(self.cursor.as_ptr()) };
    let align_offset = self.cursor.as_ptr().align_offset(layout.align());
    if let Some(needed) = align_offset.checked_add(layout.size())
      && needed <= avail
    {
      // SAFETY: `align_offset + layout.size() <= avail`, so `ptr` stays within
      // the active chunk's data region and preserves its provenance.
      let ptr = unsafe { self.cursor.byte_add(align_offset) };
      // SAFETY: `ptr + layout.size() <= end`, staying within the active chunk.
      self.cursor = unsafe { ptr.byte_add(layout.size()) };
      return Ok(ptr);
    }
    self.alloc_slow(layout)
  }

  /// Returns the total bytes currently allocated from the backing allocator
  /// across all live chunks.
  #[inline]
  pub fn allocated_bytes(&self) -> usize {
    self.allocated_bytes
  }

  #[cold]
  #[inline(never)]
  fn alloc_slow(&mut self, layout: Layout) -> Result<NonNull<u8>, AllocError> {
    let header_size = size_of::<ChunkHeader>();
    let chunk_align = layout.align().max(align_of::<ChunkHeader>());
    let first_aligned =
      header_size.checked_next_multiple_of(layout.align()).ok_or(AllocError)?;
    let min_size =
      first_aligned.checked_add(layout.size()).ok_or(AllocError)?;
    let prev_size = match self.chunk {
      // SAFETY: `chunk` points to a live `ChunkHeader`.
      Some(chunk) => unsafe { (*chunk.as_ptr()).layout.size() },
      None => 0,
    };
    let target_size =
      prev_size.saturating_mul(2).max(INITIAL_CHUNK_SIZE).max(min_size);
    let chunk_layout = Layout::from_size_align(target_size, chunk_align)
      .or_else(|_| Layout::from_size_align(min_size, chunk_align))
      .map_err(|_| AllocError)?;

    let block = self.alloc.allocate(chunk_layout)?;
    let base = block.cast::<u8>();
    let chunk_ptr = base.cast::<ChunkHeader>();
    // SAFETY: `chunk_layout.size() >= min_size >= header_size`, and `base` has
    // provenance for at least `chunk_layout.size()` bytes.
    let data = unsafe { base.byte_add(header_size) };
    // SAFETY: `chunk_layout.size() <= block.len()`, so `end` is one past the
    // end of the allocated chunk.
    let end = unsafe { base.byte_add(chunk_layout.size()) };
    // SAFETY: `chunk_ptr` is aligned to `chunk_align >= align_of::<ChunkHeader>()`
    // and valid for writing `ChunkHeader`.
    unsafe {
      chunk_ptr.as_ptr().write(ChunkHeader {
        prev: self.chunk,
        layout: chunk_layout,
        data,
      });
    }
    self.chunk = Some(chunk_ptr);
    self.allocated_bytes += chunk_layout.size();

    // SAFETY: `first_aligned` is a multiple of `layout.align()` and
    // `first_aligned <= chunk_layout.size()`.
    let ptr = unsafe { base.byte_add(first_aligned) };
    // SAFETY: `first_aligned + layout.size() <= chunk_layout.size()`.
    self.cursor = unsafe { ptr.byte_add(layout.size()) };
    self.end = end;
    Ok(ptr)
  }
}

impl Drop for Arena {
  fn drop(&mut self) {
    let mut cur = self.chunk.take();
    while let Some(chunk) = cur {
      // SAFETY: each chunk in the chain was allocated by `self.alloc` with its
      // stored `layout`.
      unsafe {
        let prev = (*chunk.as_ptr()).prev;
        let layout = (*chunk.as_ptr()).layout;
        self.alloc.deallocate(chunk.cast::<u8>(), layout);
        cur = prev;
      }
    }
  }
}

impl fmt::Debug for Arena {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.debug_struct("Arena")
      .field("allocated_bytes", &self.allocated_bytes)
      .finish_non_exhaustive()
  }
}
