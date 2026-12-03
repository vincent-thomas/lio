//! # lio-uring
//!
//! A safe, ergonomic Rust interface to Linux's io_uring asynchronous I/O framework.
//!
//! ## Overview
//!
//! io_uring is a high-performance asynchronous I/O interface for Linux that provides:
//! - Zero-copy I/O operations
//! - Batched submission and completion
//! - Support for a wide variety of operations (file, network, etc.)
//! - Advanced features like polling, registered buffers, and more
//!
//! This crate provides a thin, safe wrapper around liburing while maintaining
//! high performance and full access to io_uring features.
//!
//! ## Basic Usage
//!
//! ```rust,ignore
//! use lio_uring::{LioUring, operation::Nop};
//!
//! // Create an io_uring instance with 128 entries
//! let mut ring = LioUring::new(128)?;
//!
//! // Submit a no-op operation
//! let op = Nop::new().build();
//! unsafe { ring.push(op, 1) }?;
//! ring.submit()?;
//!
//! // Wait for completion
//! let completion = ring.wait()?;
//! assert_eq!(completion.user_data(), 1);
//! assert!(completion.is_ok());
//! ```
//!
//! ## Safety
//!
//! Most operations in io_uring involve raw pointers to user data. This crate marks
//! the `push()` method as `unsafe` because the caller must ensure:
//! - All pointers in operations remain valid until the operation completes
//! - Buffers are not accessed mutably while operations are in flight
//! - File descriptors remain valid until operations complete

// Tests use std's prelude (`vec!`, `println!`) and fixtures.
#![cfg_attr(not(test), no_std)]
#![allow(clippy::new_without_default, clippy::module_inception)]
#![deny(clippy::unwrap_used, clippy::expect_used)]

#[cfg(all(feature = "std", not(test)))]
extern crate std;

use core::mem::MaybeUninit;
use core::ptr;
use core::time::Duration;

pub mod operation;

mod bindings;
pub use bindings::__kernel_timespec as KernelTimespec;
pub use bindings::statx;

mod errno;
pub use errno::Errno;

/// A completed operation with result and metadata
#[derive(Debug, Clone, Copy)]
pub struct Completion {
  /// User data that was associated with the submission
  user_data: u64,
  /// Operation result (number of bytes transferred, or negative errno)
  res: i32,
  /// Completion flags providing additional context
  pub flags: u32,
}

impl Completion {
  /// Check if the operation succeeded
  pub fn is_ok(&self) -> bool {
    self.res >= 0
  }

  /// Get the result value
  pub fn result(&self) -> i32 {
    self.res
  }

  /// Get the user data
  pub fn user_data(&self) -> u64 {
    self.user_data
  }

  /// Check if more data is available (for multishot operations)
  pub fn has_more(&self) -> bool {
    (self.flags & bindings::IORING_CQE_F_MORE) != 0
  }

  /// Get the buffer ID (for operations using buffer selection)
  pub fn buffer_id(&self) -> Option<u16> {
    if (self.flags & bindings::IORING_CQE_F_BUFFER) != 0 {
      Some((self.flags >> bindings::IORING_CQE_BUFFER_SHIFT) as u16)
    } else {
      None
    }
  }
}

/// Submission Queue Entry flags
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SqeFlags(u8);

impl SqeFlags {
  /// No flags set
  pub const NONE: Self = Self(0);

  /// Use fixed file descriptor (from registered files)
  pub const FIXED_FILE: Self =
    Self(1 << bindings::io_uring_sqe_flags_bit_IOSQE_FIXED_FILE_BIT);

  /// Issue operation asynchronously
  pub const ASYNC: Self =
    Self(1 << bindings::io_uring_sqe_flags_bit_IOSQE_ASYNC_BIT);

  /// Link next SQE - next operation won't start until this one completes
  pub const IO_LINK: Self =
    Self(1 << bindings::io_uring_sqe_flags_bit_IOSQE_IO_LINK_BIT);

  /// Execute after previous operations complete (ordering barrier)
  pub const IO_DRAIN: Self =
    Self(1 << bindings::io_uring_sqe_flags_bit_IOSQE_IO_DRAIN_BIT);

  /// Form a hard link - if any linked operation fails, cancel remaining links
  pub const IO_HARDLINK: Self =
    Self(1 << bindings::io_uring_sqe_flags_bit_IOSQE_IO_HARDLINK_BIT);

  /// Use registered buffer (from registered buffers)
  pub const BUFFER_SELECT: Self =
    Self(1 << bindings::io_uring_sqe_flags_bit_IOSQE_BUFFER_SELECT_BIT);

  /// Don't generate completion event unless operation fails
  pub const CQE_SKIP_SUCCESS: Self =
    Self(1 << bindings::io_uring_sqe_flags_bit_IOSQE_CQE_SKIP_SUCCESS_BIT);

  /// Combine flags using bitwise OR
  pub const fn or(self, other: Self) -> Self {
    Self(self.0 | other.0)
  }

  /// Check if a flag is set
  pub const fn contains(self, other: Self) -> bool {
    (self.0 & other.0) == other.0
  }

  pub fn bits(self) -> u8 {
    self.0
  }
}

impl core::ops::BitOr for SqeFlags {
  type Output = Self;
  fn bitor(self, rhs: Self) -> Self::Output {
    self.or(rhs)
  }
}

/// A submission queue entry ready to be pushed to the ring.
pub struct Entry(pub(crate) bindings::io_uring_sqe);

impl Entry {
  pub(crate) fn into_sqe(self) -> bindings::io_uring_sqe {
    self.0
  }
}

/// Configuration parameters for io_uring initialization
#[derive(Debug, Clone)]
pub struct Params {
  /// Number of entries in the submission queue
  pub sq_entries: u32,
  /// Additional flags for io_uring setup
  pub flags: u32,
  /// CPU affinity for SQPOLL thread
  pub sq_thread_cpu: u32,
  /// Idle time in milliseconds before SQPOLL thread sleeps
  pub sq_thread_idle: u32,
}

impl Default for Params {
  fn default() -> Self {
    Self { sq_entries: 128, flags: 0, sq_thread_cpu: 0, sq_thread_idle: 0 }
  }
}

impl Params {
  /// Configure single-issuer cooperative taskrun with submit-all.
  ///
  /// Suitable for a thread-local ring: avoids inter-processor interrupts
  /// for completion task work and continues submitting a batch after a
  /// per-SQE error. Requires Linux 6.0 or newer; callers on older kernels
  /// should fall back to default flags on `EINVAL`.
  pub fn coop_taskrun(mut self) -> Self {
    self.flags |= bindings::IORING_SETUP_SINGLE_ISSUER
      | bindings::IORING_SETUP_COOP_TASKRUN
      | bindings::IORING_SETUP_TASKRUN_FLAG
      | bindings::IORING_SETUP_SUBMIT_ALL;
    self
  }

  /// Defer completion work to explicit ring entry on the creating thread.
  ///
  /// Requires Linux 6.1 or newer. All submissions and completion processing
  /// must remain on the thread that creates the ring. Call completion methods
  /// regularly to make progress; this also works with `try_wait` because the
  /// task-run notification flag makes liburing enter the kernel when needed.
  /// This does not enable a polling thread or busy-waiting.
  pub fn deferred_taskrun(mut self) -> Self {
    self.flags |= bindings::IORING_SETUP_COOP_TASKRUN
      | bindings::IORING_SETUP_TASKRUN_FLAG
      | bindings::IORING_SETUP_SINGLE_ISSUER
      | bindings::IORING_SETUP_DEFER_TASKRUN;
    self
  }

  /// Enable submission queue polling (kernel thread polls SQ)
  pub fn sqpoll(mut self, idle_ms: u32) -> Self {
    self.flags |= bindings::IORING_SETUP_SQPOLL;
    self.sq_thread_idle = idle_ms;
    self
  }

  /// Enable IO polling (busy-wait for completions, lower latency)
  pub fn iopoll(mut self) -> Self {
    self.flags |= bindings::IORING_SETUP_IOPOLL;
    self
  }
}

/// A Linux io_uring instance for high-performance async I/O.
///
/// This struct provides access to both submission and completion operations
/// on a single io_uring instance.
pub struct LioUring {
  ring: bindings::io_uring,
  flags: u32,
}

impl Drop for LioUring {
  fn drop(&mut self) {
    unsafe { bindings::io_uring_queue_exit(&raw mut self.ring) };
  }
}

impl LioUring {
  /// Create a new io_uring instance with the specified capacity.
  ///
  /// The capacity determines the size of the submission queue. The kernel
  /// may adjust this value.
  ///
  /// # Errors
  /// Returns an error if io_uring initialization fails (e.g., insufficient
  /// permissions, kernel doesn't support io_uring, or out of resources).
  pub fn new(capacity: u32) -> Result<Self, Errno> {
    Self::with_params(Params { sq_entries: capacity, ..Default::default() })
  }

  /// Create a new io_uring instance with custom parameters.
  ///
  /// # Errors
  /// Returns an error if io_uring initialization fails.
  pub fn with_params(params: Params) -> Result<Self, Errno> {
    let mut ring = MaybeUninit::zeroed();
    let mut raw_params = bindings::io_uring_params {
      sq_entries: params.sq_entries,
      cq_entries: 0,
      flags: params.flags,
      sq_thread_cpu: params.sq_thread_cpu,
      sq_thread_idle: params.sq_thread_idle,
      features: 0,
      wq_fd: 0,
      resv: [0; 3],
      sq_off: unsafe { core::mem::zeroed() },
      cq_off: unsafe { core::mem::zeroed() },
    };

    let ret = unsafe {
      bindings::io_uring_queue_init_params(
        params.sq_entries,
        ring.as_mut_ptr(),
        &raw mut raw_params,
      )
    };

    if ret < 0 {
      return Err(Errno::new(-ret));
    }

    let ring_init = unsafe { ring.assume_init() };
    let flags = ring_init.flags;

    Ok(Self { ring: ring_init, flags })
  }

  // ==================== Submission methods ====================

  /// Whether the kernel supports every requested operation code.
  /// Returns false if probing is unavailable or fails.
  pub fn supports_opcodes(&mut self, opcodes: &[u8]) -> bool {
    // SAFETY: liburing allocates the probe for this initialized ring.
    let probe =
      unsafe { bindings::io_uring_get_probe_ring(&raw mut self.ring) };
    if probe.is_null() {
      return false;
    }
    let supported = opcodes.iter().all(|&opcode| {
      // SAFETY: the probe remains live throughout these read-only queries.
      unsafe { bindings::io_uring_opcode_supported(probe, opcode as i32) != 0 }
    });
    // SAFETY: free exactly the probe allocated above, after all queries.
    unsafe { bindings::io_uring_free_probe(probe) };
    supported
  }

  /// Push an operation to the submission queue.
  ///
  /// # Safety
  /// Caller guarantees that the Entry has valid data and that any
  /// pointers within the operation point to valid data that will remain
  /// valid until the operation completes.
  ///
  /// # Errors
  /// Returns `EAGAIN` if the submission queue is full. Call `submit()` to
  /// drain the queue and try again.
  pub unsafe fn push(
    &mut self,
    entry: Entry,
    user_data: u64,
  ) -> Result<(), Errno> {
    unsafe { self.push_with_flags(entry, user_data, SqeFlags::NONE) }
  }

  #[inline]
  fn load_sq_head(&self) -> u32 {
    // SAFETY: `khead` points into the ring's mapping, which lives as long as
    // `self`, and is an aligned `u32`.
    let khead =
      unsafe { core::sync::atomic::AtomicU32::from_ptr(self.ring.sq.khead) };
    if self.is_sqpoll() {
      // Acquire: the kernel finished reading the SQE before advancing `khead`.
      khead.load(core::sync::atomic::Ordering::Acquire)
    } else {
      khead.load(core::sync::atomic::Ordering::Relaxed)
    }
  }

  /// Push an operation to the submission queue with custom flags.
  ///
  /// # Safety
  /// Same requirements as `push()`.
  ///
  /// # Errors
  /// Returns an error if the submission queue is full.
  #[inline]
  pub unsafe fn push_with_flags(
    &mut self,
    entry: Entry,
    user_data: u64,
    flags: SqeFlags,
  ) -> Result<(), Errno> {
    let head = self.load_sq_head();
    let sq = &mut self.ring.sq;
    let tail = sq.sqe_tail;
    if tail.wrapping_sub(head) >= sq.ring_entries {
      return Err(Errno::new(libc::EAGAIN));
    }
    let shift = u32::from(self.flags & bindings::IORING_SETUP_SQE128 != 0);
    let idx = ((tail & sq.ring_mask) << shift) as usize;
    sq.sqe_tail = tail.wrapping_add(1);

    let mut sqe = entry.into_sqe();
    sqe.user_data = user_data;
    // Keep flags the entry builder set, such as `BUFFER_SELECT`.
    sqe.flags |= flags.bits();

    // SAFETY: `tail.wrapping_sub(head) < sq.ring_entries`, so slot `idx` is
    // free and within `sq.sqes`. `entry` was built from a zeroed SQE, so
    // writing it initializes every field without a separate clear.
    unsafe {
      sq.sqes.add(idx).write(sqe);
    }

    Ok(())
  }

  /// Clears `IOSQE_IO_LINK` and `IOSQE_IO_HARDLINK` on the most recently
  /// pushed, not-yet-submitted SQE, if one exists.
  pub fn clear_last_sqe_link_flags(&mut self) {
    let sq = &mut self.ring.sq;
    if sq.sqe_tail == sq.sqe_head {
      return;
    }
    let last = sq.sqe_tail.wrapping_sub(1);
    let shift = u32::from(self.flags & bindings::IORING_SETUP_SQE128 != 0);
    let idx = ((last & sq.ring_mask) << shift) as usize;
    let mask = SqeFlags::IO_LINK.bits() | SqeFlags::IO_HARDLINK.bits();
    // SAFETY: `sqe_tail != sqe_head` guarantees slot `idx` holds an
    // unsubmitted SQE owned exclusively by userspace until `submit()`.
    unsafe {
      (*sq.sqes.add(idx)).flags &= !mask;
    }
  }

  /// Submit queued operations to the kernel.
  ///
  /// When SQPOLL is enabled, this avoids the syscall if the kernel thread
  /// is already running. Only enters the kernel if needed to wake the thread.
  ///
  /// Returns the number of operations submitted.
  ///
  /// # Errors
  /// Returns an error if submission fails.
  pub fn submit(&mut self) -> Result<usize, Errno> {
    if !self.is_sqpoll() {
      let ret =
        unsafe { bindings::io_uring_submit_and_wait(&raw mut self.ring, 0) };
      if ret < 0 {
        return Err(Errno::new(-ret));
      }
      return Ok(ret as usize);
    }

    // SQPOLL path: update ktail to make entries visible to kernel
    let pending = unsafe {
      let sq_tail = self.ring.sq.sqe_tail;
      let sq_head = self.ring.sq.sqe_head;

      if sq_head != sq_tail {
        self.ring.sq.sqe_head = sq_tail;
        core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
        core::ptr::write_volatile(self.ring.sq.ktail, sq_tail);
      }

      sq_tail.wrapping_sub(*self.ring.sq.khead)
    };

    if pending == 0 {
      return Ok(0);
    }

    let needs_wakeup =
      unsafe { *self.ring.sq.kflags & bindings::IORING_SQ_NEED_WAKEUP != 0 };

    if needs_wakeup {
      let ret = unsafe { bindings::io_uring_submit(&raw mut self.ring) };
      if ret < 0 {
        return Err(Errno::new(-ret));
      }
      Ok(ret as usize)
    } else {
      Ok(pending as usize)
    }
  }

  /// Submit queued operations and wait for at least `want` completions.
  ///
  /// Returns the number of operations submitted.
  pub fn submit_and_wait(&mut self, want: usize) -> Result<usize, Errno> {
    let ret = unsafe {
      bindings::io_uring_submit_and_wait(&raw mut self.ring, want as u32)
    };
    if ret < 0 {
      return Err(Errno::new(-ret));
    }
    Ok(ret as usize)
  }

  /// Submit queued operations and wait up to `timeout` for the next
  /// completion, which is returned consumed.
  ///
  /// `submit` then `wait_timeout` enter the kernel twice. This enters it
  /// once, and not at all when there is nothing to submit and a completion
  /// is ready.
  ///
  /// Returns `Ok(None)` if the timeout expires with no completion. A zero
  /// timeout still submits.
  ///
  /// # Errors
  /// Returns an error if submitting or waiting fails (other than timeout).
  /// What was queued stays queued, for the next submit, unless the kernel
  /// took it.
  pub fn submit_and_wait_timeout(
    &mut self,
    timeout: Duration,
  ) -> Result<Option<Completion>, Errno> {
    if timeout.is_zero() {
      self.submit()?;
      return self.try_wait();
    }

    let deadline = monotonic_now().saturating_add(timeout);
    let mut remaining = timeout;

    loop {
      let mut cqe_ptr = ptr::null_mut();
      let mut ts = bindings::__kernel_timespec {
        tv_sec: remaining.as_secs() as i64,
        tv_nsec: remaining.subsec_nanos() as i64,
      };
      // SAFETY: the ring is initialized, and `cqe_ptr` and `ts` are valid
      // for the call. No signal mask is passed.
      let ret = unsafe {
        bindings::io_uring_submit_and_wait_timeout(
          &raw mut self.ring,
          &raw mut cqe_ptr,
          1,
          &raw mut ts,
          ptr::null_mut(),
        )
      };

      if ret < 0 {
        match -ret {
          // A signal arrived before anything was submitted or completed.
          libc::EINTR => {}
          libc::ETIME => return Ok(None),
          errno => return Err(Errno::new(errno)),
        }
      } else if !cqe_ptr.is_null() {
        // SAFETY: liburing returned a posted completion, not yet seen.
        let cqe = unsafe { &*cqe_ptr };
        let completion = Completion {
          user_data: cqe.user_data,
          res: cqe.res,
          flags: cqe.flags,
        };
        // SAFETY: `cqe_ptr` is the completion just read, seen once.
        unsafe { bindings::io_uring_cqe_seen(&raw mut self.ring, cqe_ptr) };
        return Ok(Some(completion));
      }

      remaining = deadline.saturating_sub(monotonic_now());
      if remaining.is_zero() {
        self.submit()?;
        return self.try_wait();
      }
    }
  }

  /// Check if SQPOLL mode is enabled.
  #[inline]
  pub fn is_sqpoll(&self) -> bool {
    (self.flags & bindings::IORING_SETUP_SQPOLL) != 0
  }

  /// Get the number of free slots in the submission queue.
  #[inline]
  pub fn sq_space_left(&self) -> usize {
    let head = self.load_sq_head();
    let ready = self.ring.sq.sqe_tail.wrapping_sub(head);
    self.ring.sq.ring_entries.saturating_sub(ready) as usize
  }

  /// Whether the kernel has completions held back (CQ overflow or deferred
  /// task work) or requires a kernel entry (`IOPOLL` without `SQPOLL`)
  /// before more CQEs can appear.
  #[inline]
  pub fn cq_needs_enter(&self) -> bool {
    // SAFETY: `kflags` points into the ring's mapping, which lives as long as
    // `self`, and is an aligned `u32`.
    let kflags = unsafe {
      core::sync::atomic::AtomicU32::from_ptr(self.ring.sq.kflags)
        .load(core::sync::atomic::Ordering::Relaxed)
    };
    let needs_flush = kflags
      & (bindings::IORING_SQ_CQ_OVERFLOW | bindings::IORING_SQ_TASKRUN)
      != 0;
    let iopoll_only = (self.flags
      & (bindings::IORING_SETUP_IOPOLL | bindings::IORING_SETUP_SQPOLL))
      == bindings::IORING_SETUP_IOPOLL;
    needs_flush || iopoll_only
  }

  // ==================== Completion methods ====================

  /// Wait for and retrieve the next completion.
  ///
  /// This blocks until at least one completion is available.
  ///
  /// # Errors
  /// Returns an error if waiting fails.
  pub fn wait(&mut self) -> Result<Completion, Errno> {
    loop {
      let mut cqe_ptr = ptr::null_mut();
      let ret = unsafe {
        bindings::io_uring_wait_cqe(&raw mut self.ring, &raw mut cqe_ptr)
      };

      if ret < 0 {
        let errno = -ret;
        if errno == libc::EINTR {
          continue;
        }
        return Err(Errno::new(errno));
      }

      let cqe = unsafe { &*cqe_ptr };
      let completion =
        Completion { user_data: cqe.user_data, res: cqe.res, flags: cqe.flags };

      unsafe { bindings::io_uring_cqe_seen(&raw mut self.ring, cqe_ptr) };

      return Ok(completion);
    }
  }

  /// Wait for and retrieve the next completion with a timeout.
  ///
  /// Returns `Ok(None)` if the timeout expires with no completions.
  ///
  /// # Errors
  /// Returns an error if waiting fails (other than timeout).
  pub fn wait_timeout(
    &mut self,
    timeout: Duration,
  ) -> Result<Option<Completion>, Errno> {
    if timeout.is_zero() {
      return Ok(None);
    }

    let deadline = monotonic_now().saturating_add(timeout);
    let mut remaining = timeout;

    loop {
      let mut cqe_ptr = ptr::null_mut();
      let mut ts = bindings::__kernel_timespec {
        tv_sec: remaining.as_secs() as i64,
        tv_nsec: remaining.subsec_nanos() as i64,
      };

      // SAFETY: the ring is initialized, and `cqe_ptr` and `ts` are valid
      // for the call.
      let ret = unsafe {
        bindings::io_uring_wait_cqe_timeout(
          &raw mut self.ring,
          &raw mut cqe_ptr,
          &raw mut ts,
        )
      };

      if ret < 0 {
        match -ret {
          libc::EINTR => {}
          libc::ETIME => return Ok(None),
          errno => return Err(Errno::new(errno)),
        }
      } else if !cqe_ptr.is_null() {
        // SAFETY: liburing returned a posted completion, not yet seen.
        let cqe = unsafe { &*cqe_ptr };
        let completion = Completion {
          user_data: cqe.user_data,
          res: cqe.res,
          flags: cqe.flags,
        };

        // SAFETY: `cqe_ptr` is the completion just read, seen once.
        unsafe { bindings::io_uring_cqe_seen(&raw mut self.ring, cqe_ptr) };

        return Ok(Some(completion));
      }

      remaining = deadline.saturating_sub(monotonic_now());
      if remaining.is_zero() {
        return Ok(None);
      }
    }
  }

  /// Try to retrieve the next completion without blocking.
  ///
  /// Returns `None` if no completions are available.
  ///
  /// # Errors
  /// Returns an error if peeking fails (not including "no data available").
  pub fn try_wait(&mut self) -> Result<Option<Completion>, Errno> {
    let mut cqe_ptr = ptr::null_mut();
    let ret = unsafe {
      bindings::io_uring_peek_cqe(&raw mut self.ring, &raw mut cqe_ptr)
    };

    if ret < 0 {
      if -ret == libc::EAGAIN {
        return Ok(None);
      }
      return Err(Errno::new(-ret));
    }

    if cqe_ptr.is_null() {
      return Ok(None);
    }

    let cqe = unsafe { &*cqe_ptr };
    let completion =
      Completion { user_data: cqe.user_data, res: cqe.res, flags: cqe.flags };

    unsafe { bindings::io_uring_cqe_seen(&raw mut self.ring, cqe_ptr) };

    Ok(Some(completion))
  }

  /// Takes every completion the ring holds now, oldest first, handing each
  /// to `f`, and returns how many that was.
  ///
  /// This is [`try_wait`](Self::try_wait) in a loop, without its two calls
  /// into liburing per completion: the ring is read in place and its head
  /// moved once. It never enters the kernel, so completions the kernel is
  /// holding back (an overflowed queue, or task work it defers until it is
  /// asked) stay where they are. A [`try_wait`](Self::try_wait) after this
  /// returns brings those in.
  ///
  /// If `f` panics, the completions it was given are taken, and the rest
  /// stay in the ring.
  #[inline]
  pub fn drain_ready(&mut self, mut f: impl FnMut(Completion)) -> usize {
    // A kernel without `EXT_ARG` gets liburing's own timeout entries in the
    // ring, which liburing knows to skip.
    if self.ring.features & bindings::IORING_FEAT_EXT_ARG == 0 {
      let mut taken = 0;
      while let Ok(Some(completion)) = self.try_wait() {
        f(completion);
        taken += 1;
      }
      return taken;
    }
    let cq = &self.ring.cq;
    let shift = u32::from(self.ring.flags & bindings::IORING_SETUP_CQE32 != 0);
    // SAFETY: `khead` and `ktail` point into the ring's mapping, which lives
    // as long as `self`, and are aligned `u32`s. The kernel writes the tail
    // and reads the head; only this thread, which has `&mut self`, writes
    // the head.
    let (khead, ktail) = unsafe {
      (
        core::sync::atomic::AtomicU32::from_ptr(cq.khead),
        core::sync::atomic::AtomicU32::from_ptr(cq.ktail),
      )
    };
    // Acquire: the entries before the tail are written before it.
    let tail = ktail.load(core::sync::atomic::Ordering::Acquire);
    let mut head = khead.load(core::sync::atomic::Ordering::Relaxed);
    /// Gives the kernel back the room of the entries read, also when `f`
    /// panics.
    struct Advance<'a> {
      khead: &'a core::sync::atomic::AtomicU32,
      head: u32,
    }
    impl Drop for Advance<'_> {
      fn drop(&mut self) {
        // Release: the entries are read before the kernel may reuse them.
        self.khead.store(self.head, core::sync::atomic::Ordering::Release);
      }
    }
    let start = head;
    let mut advance = Advance { khead, head };
    let mut taken = 0;
    while head != tail {
      // SAFETY: entries between the head and the tail are the kernel's
      // completions, and the index is masked into the array.
      let cqe =
        unsafe { &*cq.cqes.add(((head & cq.ring_mask) << shift) as usize) };
      // A 32-byte entry in a ring of mixed sizes takes two places.
      head = head.wrapping_add(
        1 << u32::from(cqe.flags & bindings::IORING_CQE_F_32 != 0),
      );
      if cqe.flags & bindings::IORING_CQE_F_SKIP == 0 {
        let completion = Completion {
          user_data: cqe.user_data,
          res: cqe.res,
          flags: cqe.flags,
        };
        advance.head = head;
        f(completion);
        taken += 1;
      }
      advance.head = head;
    }
    if head == start {
      // Nothing read: nothing to give back.
      core::mem::forget(advance);
    }
    taken
  }

  /// Peek at the next completion without removing it from the queue.
  ///
  /// Returns `None` if no completions are available.
  pub fn peek(&self) -> Result<Option<Completion>, Errno> {
    let mut cqe_ptr = ptr::null_mut();
    let ret = unsafe {
      bindings::io_uring_peek_cqe(
        &self.ring as *const _ as *mut _,
        &raw mut cqe_ptr,
      )
    };

    if ret < 0 {
      if -ret == libc::EAGAIN {
        return Ok(None);
      }
      return Err(Errno::new(-ret));
    }

    if cqe_ptr.is_null() {
      return Ok(None);
    }

    let cqe = unsafe { &*cqe_ptr };
    Ok(Some(Completion {
      user_data: cqe.user_data,
      res: cqe.res,
      flags: cqe.flags,
    }))
  }

  /// Get the number of available completions ready to be consumed.
  #[inline]
  pub fn cq_ready(&self) -> usize {
    let cq = &self.ring.cq;
    // SAFETY: `khead` and `ktail` point into the ring's mapping, which lives
    // as long as `self`, and are aligned `u32`s.
    let (khead, ktail) = unsafe {
      (
        core::sync::atomic::AtomicU32::from_ptr(cq.khead),
        core::sync::atomic::AtomicU32::from_ptr(cq.ktail),
      )
    };
    let tail = ktail.load(core::sync::atomic::Ordering::Acquire);
    let head = khead.load(core::sync::atomic::Ordering::Relaxed);
    tail.wrapping_sub(head) as usize
  }

  // ==================== Registration methods ====================

  /// Register fixed buffers for zero-copy I/O.
  ///
  /// Pre-registers buffers with the kernel to enable zero-copy operations.
  /// Registered buffers can be used with `ReadFixed` and `WriteFixed` operations.
  ///
  /// # Safety
  /// Each `iovec` must describe memory that stays valid, and is not moved,
  /// until it is unregistered or the io_uring instance is dropped.
  ///
  /// # Errors
  /// Returns an error if registration fails (e.g., insufficient resources).
  pub unsafe fn register_buffers(
    &mut self,
    buffers: &[libc::iovec],
  ) -> Result<(), Errno> {
    let ret = unsafe {
      bindings::io_uring_register_buffers(
        &raw mut self.ring,
        buffers.as_ptr().cast(),
        buffers.len() as u32,
      )
    };

    if ret < 0 {
      return Err(Errno::new(-ret));
    }
    Ok(())
  }

  /// Unregister previously registered buffers.
  pub fn unregister_buffers(&mut self) -> Result<(), Errno> {
    let ret =
      unsafe { bindings::io_uring_unregister_buffers(&raw mut self.ring) };

    if ret < 0 {
      return Err(Errno::new(-ret));
    }
    Ok(())
  }

  /// Register fixed file descriptors.
  ///
  /// Pre-registers file descriptors with the kernel. Registered files can be
  /// referenced by index instead of fd, avoiding fd lookup overhead.
  ///
  /// # Errors
  /// Returns an error if registration fails.
  pub fn register_files(&mut self, fds: &[i32]) -> Result<(), Errno> {
    let ret = unsafe {
      bindings::io_uring_register_files(
        &raw mut self.ring,
        fds.as_ptr(),
        fds.len() as u32,
      )
    };

    if ret < 0 {
      return Err(Errno::new(-ret));
    }
    Ok(())
  }

  /// Update registered files at specific indices.
  ///
  /// Replace file descriptors at the given indices. Use -1 to remove a file.
  pub fn register_files_update(
    &mut self,
    offset: u32,
    fds: &[i32],
  ) -> Result<(), Errno> {
    let ret = unsafe {
      bindings::io_uring_register_files_update(
        &raw mut self.ring,
        offset,
        fds.as_ptr(),
        fds.len() as u32,
      )
    };

    if ret < 0 {
      return Err(Errno::new(-ret));
    }
    Ok(())
  }

  /// Unregister all previously registered files.
  pub fn unregister_files(&mut self) -> Result<(), Errno> {
    let ret =
      unsafe { bindings::io_uring_unregister_files(&raw mut self.ring) };

    if ret < 0 {
      return Err(Errno::new(-ret));
    }
    Ok(())
  }

  /// Restrict kernel-allocated direct descriptors (`IORING_FILE_INDEX_ALLOC`)
  /// to `[offset, offset + len)`, keeping slots outside that range free for
  /// caller-managed fixed indices.
  pub fn register_file_alloc_range(
    &mut self,
    offset: u32,
    len: u32,
  ) -> Result<(), Errno> {
    let ret = unsafe {
      bindings::io_uring_register_file_alloc_range(
        &raw mut self.ring,
        offset,
        len,
      )
    };
    if ret < 0 {
      return Err(Errno::new(-ret));
    }
    Ok(())
  }

  /// # Safety
  /// `ring_addr` must point to page-aligned memory of at least
  /// `ring_entries * size_of::<BufRingEntry>()` bytes that stays valid until
  /// unregistered or this ring is dropped.
  pub unsafe fn register_buf_ring(
    &mut self,
    ring_addr: u64,
    ring_entries: u32,
    bgid: u16,
  ) -> Result<(), Errno> {
    let mut reg: bindings::io_uring_buf_reg = unsafe { core::mem::zeroed() };
    reg.ring_addr = ring_addr;
    reg.ring_entries = ring_entries;
    reg.bgid = bgid;
    let ret = unsafe {
      bindings::io_uring_register_buf_ring(&raw mut self.ring, &raw mut reg, 0)
    };
    if ret < 0 {
      return Err(Errno::new(-ret));
    }
    Ok(())
  }

  pub fn unregister_buf_ring(&mut self, bgid: u16) -> Result<(), Errno> {
    let ret = unsafe {
      bindings::io_uring_unregister_buf_ring(
        &raw mut self.ring,
        i32::from(bgid),
      )
    };
    if ret < 0 {
      return Err(Errno::new(-ret));
    }
    Ok(())
  }
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct BufRingEntry {
  pub addr: u64,
  pub len: u32,
  pub bid: u16,
  pub resv: u16,
}

const _: () = assert!(
  core::mem::size_of::<BufRingEntry>()
    == core::mem::size_of::<bindings::io_uring_buf>()
);
const _: () = assert!(
  core::mem::align_of::<BufRingEntry>()
    == core::mem::align_of::<bindings::io_uring_buf>()
);
const _: () = assert!(
  core::mem::size_of::<BufRingEntry>()
    == core::mem::size_of::<bindings::io_uring_buf_ring>()
);
const _: () = assert!(core::mem::offset_of!(BufRingEntry, resv) == 14);

impl BufRingEntry {
  /// # Safety
  /// `ring` must point to an allocated buffer ring with at least `index + 1`
  /// entries, and slot `index` must not currently be read by the kernel.
  #[inline]
  pub unsafe fn write_slot(
    ring: *mut Self,
    index: usize,
    addr: u64,
    len: u32,
    bid: u16,
  ) {
    let slot = unsafe { ring.add(index) };
    // Entry 0 overlaps the ring header where `resv` holds `tail`, so only
    // `addr`, `len`, and `bid` are written here.
    unsafe {
      (&raw mut (*slot).addr).write(addr);
      (&raw mut (*slot).len).write(len);
      (&raw mut (*slot).bid).write(bid);
    }
  }

  /// # Safety
  /// `ring` must point to an initialized, properly aligned buffer ring.
  #[inline]
  pub unsafe fn store_tail(ring: *mut Self, tail: u16) {
    let tail_ptr = unsafe { &raw mut (*ring).resv };
    unsafe {
      core::sync::atomic::AtomicU16::from_ptr(tail_ptr)
        .store(tail, core::sync::atomic::Ordering::Release);
    }
  }
}

/// Time on the monotonic clock, which `wait_timeout` measures its deadline
/// against.
fn monotonic_now() -> Duration {
  let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
  // SAFETY: `ts` is a valid, writable timespec.
  let ret = unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &raw mut ts) };
  // CLOCK_MONOTONIC is always present on Linux, and the pointer is valid.
  assert_eq!(ret, 0, "clock_gettime(CLOCK_MONOTONIC) failed");
  Duration::new(ts.tv_sec as u64, ts.tv_nsec as u32)
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn test_probe_known_and_unknown_opcodes() {
    let mut ring = LioUring::new(8).unwrap();
    assert!(ring.supports_opcodes(&[operation::Nop::CODE]));
    assert!(!ring.supports_opcodes(&[u8::MAX]));
  }

  // ==========================================================================
  // Completion Tests (unit tests - no kernel needed)
  // ==========================================================================

  #[test]
  fn test_completion_is_ok_positive() {
    let c = Completion { user_data: 1, res: 0, flags: 0 };
    assert!(c.is_ok());

    let c = Completion { user_data: 1, res: 100, flags: 0 };
    assert!(c.is_ok());
  }

  #[test]
  fn test_completion_is_ok_negative() {
    let c = Completion { user_data: 1, res: -1, flags: 0 };
    assert!(!c.is_ok());

    let c = Completion { user_data: 1, res: -libc::EBADF, flags: 0 };
    assert!(!c.is_ok());
  }

  #[test]
  fn test_completion_result() {
    let c = Completion { user_data: 1, res: 42, flags: 0 };
    assert_eq!(c.result(), 42);

    let c = Completion { user_data: 1, res: -libc::EINVAL, flags: 0 };
    assert_eq!(c.result(), -libc::EINVAL);
  }

  #[test]
  fn test_completion_user_data() {
    let c = Completion { user_data: 0xDEADBEEF, res: 0, flags: 0 };
    assert_eq!(c.user_data(), 0xDEADBEEF);

    let c = Completion { user_data: u64::MAX, res: 0, flags: 0 };
    assert_eq!(c.user_data(), u64::MAX);
  }

  #[test]
  fn test_completion_has_more() {
    let c = Completion { user_data: 1, res: 0, flags: 0 };
    assert!(!c.has_more());

    let c =
      Completion { user_data: 1, res: 0, flags: bindings::IORING_CQE_F_MORE };
    assert!(c.has_more());
  }

  #[test]
  fn test_completion_buffer_id_none() {
    let c = Completion { user_data: 1, res: 0, flags: 0 };
    assert_eq!(c.buffer_id(), None);
  }

  #[test]
  fn test_completion_buffer_id_some() {
    let buffer_id: u16 = 42;
    let flags = bindings::IORING_CQE_F_BUFFER
      | ((buffer_id as u32) << bindings::IORING_CQE_BUFFER_SHIFT);
    let c = Completion { user_data: 1, res: 0, flags };
    assert_eq!(c.buffer_id(), Some(42));
  }

  // ==========================================================================
  // SqeFlags Tests (unit tests - no kernel needed)
  // ==========================================================================

  #[test]
  fn test_sqe_flags_none_is_zero() {
    assert_eq!(SqeFlags::NONE.bits(), 0);
  }

  #[test]
  fn test_sqe_flags_individual_values() {
    assert_ne!(SqeFlags::FIXED_FILE.bits(), 0);
    assert_ne!(SqeFlags::ASYNC.bits(), 0);
    assert_ne!(SqeFlags::IO_LINK.bits(), 0);
    assert_ne!(SqeFlags::IO_DRAIN.bits(), 0);
    assert_ne!(SqeFlags::IO_HARDLINK.bits(), 0);
    assert_ne!(SqeFlags::BUFFER_SELECT.bits(), 0);
    assert_ne!(SqeFlags::CQE_SKIP_SUCCESS.bits(), 0);
  }

  #[test]
  fn test_sqe_flags_or_combines() {
    let combined = SqeFlags::ASYNC.or(SqeFlags::IO_LINK);
    assert_eq!(
      combined.bits(),
      SqeFlags::ASYNC.bits() | SqeFlags::IO_LINK.bits()
    );
  }

  #[test]
  fn test_sqe_flags_bitor_operator() {
    let combined = SqeFlags::ASYNC | SqeFlags::IO_DRAIN;
    assert_eq!(
      combined.bits(),
      SqeFlags::ASYNC.bits() | SqeFlags::IO_DRAIN.bits()
    );
  }

  #[test]
  fn test_sqe_flags_contains_true() {
    let flags = SqeFlags::ASYNC | SqeFlags::IO_LINK;
    assert!(flags.contains(SqeFlags::ASYNC));
    assert!(flags.contains(SqeFlags::IO_LINK));
  }

  #[test]
  fn test_sqe_flags_contains_false() {
    let flags = SqeFlags::ASYNC | SqeFlags::IO_LINK;
    assert!(!flags.contains(SqeFlags::FIXED_FILE));
    assert!(!flags.contains(SqeFlags::IO_DRAIN));
  }

  #[test]
  fn test_sqe_flags_contains_none() {
    let flags = SqeFlags::ASYNC;
    assert!(flags.contains(SqeFlags::NONE)); // NONE (0) is always contained
  }

  #[test]
  fn test_sqe_flags_multiple_or() {
    let flags = SqeFlags::ASYNC
      | SqeFlags::IO_LINK
      | SqeFlags::FIXED_FILE
      | SqeFlags::IO_DRAIN;
    assert!(flags.contains(SqeFlags::ASYNC));
    assert!(flags.contains(SqeFlags::IO_LINK));
    assert!(flags.contains(SqeFlags::FIXED_FILE));
    assert!(flags.contains(SqeFlags::IO_DRAIN));
  }

  // ==========================================================================
  // Params Tests (unit tests - no kernel needed)
  // ==========================================================================

  #[test]
  fn test_params_default() {
    let params = Params::default();
    assert_eq!(params.sq_entries, 128);
    assert_eq!(params.flags, 0);
    assert_eq!(params.sq_thread_cpu, 0);
    assert_eq!(params.sq_thread_idle, 0);
  }

  #[test]
  fn test_params_coop_taskrun() {
    let params = Params::default().coop_taskrun();
    assert_eq!(
      params.flags,
      bindings::IORING_SETUP_SINGLE_ISSUER
        | bindings::IORING_SETUP_COOP_TASKRUN
        | bindings::IORING_SETUP_TASKRUN_FLAG
        | bindings::IORING_SETUP_SUBMIT_ALL
    );
    assert_eq!(params.flags & bindings::IORING_SETUP_DEFER_TASKRUN, 0);
    assert_eq!(params.flags & bindings::IORING_SETUP_SQPOLL, 0);
  }

  #[test]
  fn test_params_deferred_taskrun() {
    let params = Params::default().deferred_taskrun();
    assert_eq!(
      params.flags,
      bindings::IORING_SETUP_COOP_TASKRUN
        | bindings::IORING_SETUP_TASKRUN_FLAG
        | bindings::IORING_SETUP_SINGLE_ISSUER
        | bindings::IORING_SETUP_DEFER_TASKRUN
    );
    assert_eq!(params.flags & bindings::IORING_SETUP_SQPOLL, 0);
  }

  #[test]
  fn test_params_sqpoll() {
    let params = Params::default().sqpoll(1000);
    assert!((params.flags & bindings::IORING_SETUP_SQPOLL) != 0);
    assert_eq!(params.sq_thread_idle, 1000);
  }

  #[test]
  fn test_params_iopoll() {
    let params = Params::default().iopoll();
    assert!((params.flags & bindings::IORING_SETUP_IOPOLL) != 0);
  }

  #[test]
  fn test_params_chained() {
    let params = Params::default().sqpoll(500).iopoll();
    assert!((params.flags & bindings::IORING_SETUP_SQPOLL) != 0);
    assert!((params.flags & bindings::IORING_SETUP_IOPOLL) != 0);
    assert_eq!(params.sq_thread_idle, 500);
  }
}
