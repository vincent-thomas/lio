//! Multi-step byte-stream helpers (`copy`, `copy_n`, `read_exact`, `write_all`, and `_at` variants).
//!
//! Unlike single-syscall [`api`](crate::api) leaves, these models loop across
//! short reads and short writes until the requested byte count or EOF is
//! reached, returning `(Result<...>, B)` with the caller's buffer intact.

use alloc_crate::vec::Vec;
use core::alloc::Allocator;
use core::mem::MaybeUninit;

use crate::alloc::AllocHandle;
use crate::api::ops;
use crate::buf::{BufResult, IoBytes, IoBytesMut, Slice, SliceMut};
use crate::error::{Error, Result};
use crate::model::{Cx, OpModel, Step};
use crate::{AsHandle, Handle, Io};

const DEFAULT_BUF_SIZE: usize = 64 * 1024;

#[inline]
pub fn copy(reader: &impl AsHandle, writer: &impl AsHandle) -> Io<Copy> {
  copy_n(reader, writer, u64::MAX)
}

#[inline]
pub fn copy_n(
  reader: &impl AsHandle,
  writer: &impl AsHandle,
  limit: u64,
) -> Io<Copy> {
  Io::new(Copy::new(
    reader.as_handle().clone(),
    writer.as_handle().clone(),
    limit,
  ))
}

struct CappedBuf {
  buf: Vec<u8, AllocHandle>,
  cap: usize,
}

impl CappedBuf {
  fn new(buf: Vec<u8, AllocHandle>, cap: usize) -> Self {
    let cap = cap.min(buf.capacity());
    Self { buf, cap }
  }

  fn into_inner(self) -> Vec<u8, AllocHandle> {
    self.buf
  }
}

// SAFETY: `Vec<u8, AllocHandle>` keeps its allocation at a stable address.
unsafe impl IoBytes for CappedBuf {
  #[inline]
  fn as_slice(&self) -> &[u8] {
    &self.buf
  }
}

// SAFETY: `as_uninit_mut` exposes `0..self.cap` (`<= buf.capacity()`), and
// `set_init` checks `len <= self.cap`.
unsafe impl IoBytesMut for CappedBuf {
  #[inline]
  fn capacity(&self) -> usize {
    self.cap
  }

  #[inline]
  unsafe fn as_uninit_mut(&mut self) -> &mut [MaybeUninit<u8>] {
    let cap = self.cap;
    // SAFETY: caller upholds not writing uninit bytes into initialized memory.
    let slice = unsafe { self.buf.as_uninit_mut() };
    &mut slice[..cap]
  }

  #[inline]
  unsafe fn set_init(&mut self, len: usize) {
    assert!(len <= self.cap, "set_init exceeds CappedBuf limit");
    // SAFETY: caller guarantees `len` bytes were initialized (`len <= cap`).
    unsafe { self.buf.set_len(len) };
  }
}

pub struct Copy {
  reader: Handle,
  writer: Handle,
  read: u64,
  limit: u64,
  eof: bool,
  reading: Option<ops::Read<CappedBuf>>,
  writing: Option<ops::Write<Slice<Vec<u8, AllocHandle>>>>,
  ready: Option<Vec<u8, AllocHandle>>,
  spare: Option<Vec<u8, AllocHandle>>,
}

impl Copy {
  fn new(reader: Handle, writer: Handle, limit: u64) -> Self {
    Self {
      reader,
      writer,
      read: 0,
      limit,
      eof: false,
      reading: None,
      writing: None,
      ready: None,
      spare: None,
    }
  }

  fn next_read(&mut self, alloc: AllocHandle) -> ops::Read<CappedBuf> {
    let len = (self.limit - self.read).min(DEFAULT_BUF_SIZE as u64) as usize;
    let buf =
      self.spare.take().unwrap_or_else(|| Vec::with_capacity_in(len, alloc));
    ops::Read::new(self.reader.clone(), CappedBuf::new(buf, len), None)
  }

  fn write_slice(
    &self,
    chunk: Vec<u8, AllocHandle>,
    offset: usize,
  ) -> ops::Write<Slice<Vec<u8, AllocHandle>>> {
    let len = chunk.len();
    ops::Write::new(self.writer.clone(), Slice::new(chunk, offset, len), None)
  }

  fn poll_writing(&mut self, cx: &mut Cx<'_>) -> Result<bool> {
    let Some(write) = &mut self.writing else {
      return Ok(false);
    };
    let Step::Done(done, _) = write.poll(cx.reborrow()) else {
      return Ok(false);
    };
    self.writing = None;
    match done {
      (Ok(0), _) => Err(Error::write_zero()),
      (Ok(written), slice) => {
        let next_start = slice.start() + written;
        let end = slice.end();
        let mut chunk = slice.into_inner();
        if next_start < end {
          self.writing = Some(self.write_slice(chunk, next_start));
        } else {
          chunk.clear();
          self.spare.get_or_insert(chunk);
        }
        Ok(true)
      }
      (Err(err), _) => Err(err),
    }
  }

  fn poll_reading(&mut self, cx: &mut Cx<'_>) -> Result<bool> {
    let Some(read) = &mut self.reading else {
      return Ok(false);
    };
    let Step::Done(done, _) = read.poll(cx.reborrow()) else {
      return Ok(false);
    };
    self.reading = None;
    match done {
      (Ok(0), buf) => {
        self.eof = true;
        self.spare = Some(buf.into_inner());
        Ok(true)
      }
      (Ok(n), buf) => {
        self.read += n as u64;
        self.ready = Some(buf.into_inner());
        Ok(true)
      }
      (Err(err), _) => Err(err),
    }
  }
}

impl OpModel for Copy {
  type Item = Result<u64>;

  fn poll<'a>(&mut self, mut cx: Cx<'a>) -> Step<'a, Self::Item> {
    loop {
      let mut progressed = crate::try_ok!(cx, self.poll_writing(&mut cx));
      progressed |= crate::try_ok!(cx, self.poll_reading(&mut cx));

      if self.writing.is_none()
        && let Some(chunk) = self.ready.take()
      {
        self.writing = Some(self.write_slice(chunk, 0));
        progressed = true;
      }

      let more = !self.eof && self.read < self.limit;
      if more && self.reading.is_none() && self.ready.is_none() {
        let alloc = cx.alloc();
        self.reading = Some(self.next_read(alloc));
        progressed = true;
      }

      if self.reading.is_none() && self.writing.is_none() && !more {
        return Step::Done(Ok(self.read), cx);
      }
      if !progressed {
        return Step::Pending(cx.park());
      }
    }
  }
}

/// Writes the entire buffer to `writer`.
///
/// Multi-step composites do not implement [`Atomic`](crate::model::Atomic), so calling
/// `.timeout(...)` directly on `write_all` fails at compile time:
///
/// ```compile_fail
/// use core::time::Duration;
/// use lio::Handle;
///
/// fn reject_write_all_timeout(buf: &'static [u8]) {
///   let _ = lio::io::write_all(&Handle::stdout(), buf)
///     .timeout(Duration::from_millis(10));
/// }
/// ```
#[inline]
pub fn write_all<B: IoBytes + 'static>(
  writer: &impl AsHandle,
  buf: B,
) -> Io<WriteAll<B>> {
  Io::new(WriteAll::new(writer.as_handle().clone(), buf, None))
}

#[inline]
pub fn write_all_at<B: IoBytes + 'static>(
  file: &impl AsHandle,
  buf: B,
  offset: u64,
) -> Io<WriteAll<B>> {
  Io::new(WriteAll::new(file.as_handle().clone(), buf, Some(offset)))
}

pub struct WriteAll<B: IoBytes + 'static> {
  writer: Handle,
  offset: Option<u64>,
  state: WriteAllState<B>,
}

enum WriteAllState<B: IoBytes + 'static> {
  Idle(Option<B>),
  Writing(ops::Write<Slice<B>>),
}

impl<B: IoBytes + 'static> WriteAll<B> {
  fn new(writer: Handle, buf: B, offset: Option<u64>) -> Self {
    Self { writer, offset, state: WriteAllState::Idle(Some(buf)) }
  }
}

impl<B: IoBytes + 'static> OpModel for WriteAll<B> {
  type Item = BufResult<(), B>;

  fn poll<'a>(&mut self, mut cx: Cx<'a>) -> Step<'a, Self::Item> {
    loop {
      match &mut self.state {
        WriteAllState::Idle(slot) => {
          let buf = slot.take().unwrap_or_else(|| unreachable!());
          let total = buf.as_slice().len();
          if total == 0 {
            return Step::Done((Ok(()), buf), cx);
          }
          let op = ops::Write::new(
            self.writer.clone(),
            Slice::new(buf, 0, total),
            self.offset,
          );
          self.state = WriteAllState::Writing(op);
        }
        WriteAllState::Writing(op) => {
          let (res, slice) = crate::ready!(cx, *op);
          let start = slice.start();
          let end = slice.end();
          let buf = slice.into_inner();
          let written = match res {
            Ok(0) => return Step::Done((Err(Error::write_zero()), buf), cx),
            Ok(n) => n,
            Err(err) => return Step::Done((Err(err), buf), cx),
          };
          let next_start = start + written;
          if next_start >= end {
            return Step::Done((Ok(()), buf), cx);
          }
          let next_off = self.offset.map(|off| off + next_start as u64);
          self.state = WriteAllState::Writing(ops::Write::new(
            self.writer.clone(),
            Slice::new(buf, next_start, end),
            next_off,
          ));
        }
      }
    }
  }
}

#[inline]
pub fn read_exact<B: IoBytesMut + 'static>(
  reader: &impl AsHandle,
  buf: B,
) -> Io<ReadExact<B>> {
  Io::new(ReadExact::new(reader.as_handle().clone(), buf, None))
}

#[inline]
pub fn read_exact_at<B: IoBytesMut + 'static>(
  file: &impl AsHandle,
  buf: B,
  offset: u64,
) -> Io<ReadExact<B>> {
  Io::new(ReadExact::new(file.as_handle().clone(), buf, Some(offset)))
}

pub struct ReadExact<B: IoBytesMut + 'static> {
  reader: Handle,
  offset: Option<u64>,
  state: ReadExactState<B>,
}

enum ReadExactState<B: IoBytesMut + 'static> {
  Idle(Option<B>),
  Reading(ops::Read<SliceMut<B>>),
}

impl<B: IoBytesMut + 'static> ReadExact<B> {
  fn new(reader: Handle, buf: B, offset: Option<u64>) -> Self {
    Self { reader, offset, state: ReadExactState::Idle(Some(buf)) }
  }
}

impl<B: IoBytesMut + 'static> OpModel for ReadExact<B> {
  type Item = BufResult<(), B>;

  fn poll<'a>(&mut self, mut cx: Cx<'a>) -> Step<'a, Self::Item> {
    loop {
      match &mut self.state {
        ReadExactState::Idle(slot) => {
          let mut buf = slot.take().unwrap_or_else(|| unreachable!());
          let cap = buf.capacity();
          if cap == 0 {
            return Step::Done((Ok(()), buf), cx);
          }
          // SAFETY: zero bytes initialized resets length to 0 within capacity.
          unsafe { buf.set_init(0) };
          let op = ops::Read::new(
            self.reader.clone(),
            SliceMut::new(buf, 0, cap),
            self.offset,
          );
          self.state = ReadExactState::Reading(op);
        }
        ReadExactState::Reading(op) => {
          let (res, slice) = crate::ready!(cx, *op);
          let start = slice.start();
          let end = slice.end();
          let mut buf = slice.into_inner();
          let got = match res {
            Ok(0) => {
              // SAFETY: `0..start` was initialized by earlier iterations.
              unsafe { buf.set_init(start) };
              return Step::Done((Err(Error::unexpected_eof()), buf), cx);
            }
            Ok(n) => n,
            Err(err) => {
              // SAFETY: `0..start` was initialized by earlier iterations.
              unsafe { buf.set_init(start) };
              return Step::Done((Err(err), buf), cx);
            }
          };
          let next_start = start + got;
          if next_start >= end {
            // SAFETY: `0..end` was initialized across iterations.
            unsafe { buf.set_init(end) };
            return Step::Done((Ok(()), buf), cx);
          }
          let next_off = self.offset.map(|off| off + next_start as u64);
          self.state = ReadExactState::Reading(ops::Read::new(
            self.reader.clone(),
            SliceMut::new(buf, next_start, end),
            next_off,
          ));
        }
      }
    }
  }
}

pub(crate) struct SpareTail<A: Allocator + 'static>(pub(crate) Vec<u8, A>);

// SAFETY: `Vec<u8, A>` keeps its heap allocation at a stable address.
unsafe impl<A: Allocator + 'static> IoBytes for SpareTail<A> {
  #[inline]
  fn as_slice(&self) -> &[u8] {
    &self.0
  }
}

// SAFETY: exposes `spare_capacity_mut()` and advances `len` by `n` initialized
// bytes within spare capacity.
unsafe impl<A: Allocator + 'static> IoBytesMut for SpareTail<A> {
  #[inline]
  fn capacity(&self) -> usize {
    self.0.capacity() - self.0.len()
  }

  #[inline]
  unsafe fn as_uninit_mut(&mut self) -> &mut [MaybeUninit<u8>] {
    self.0.spare_capacity_mut()
  }

  #[inline]
  unsafe fn set_init(&mut self, len: usize) {
    let cur = self.0.len();
    assert!(cur + len <= self.0.capacity(), "SpareTail overflow");
    // SAFETY: `0..cur` was already initialized, and caller initialized `len`
    // bytes at `spare_capacity_mut()`.
    unsafe { self.0.set_len(cur + len) };
  }
}

#[inline]
pub fn read_to_end<A: Allocator + 'static>(
  reader: &impl AsHandle,
  buf: Vec<u8, A>,
) -> Io<ReadToEnd<A>> {
  Io::new(ReadToEnd {
    reader: reader.as_handle().clone(),
    read_total: 0,
    state: ReadToEndState::Idle(Some(buf)),
  })
}

pub struct ReadToEnd<A: Allocator + 'static = AllocHandle> {
  reader: Handle,
  read_total: usize,
  state: ReadToEndState<A>,
}

enum ReadToEndState<A: Allocator + 'static> {
  Idle(Option<Vec<u8, A>>),
  Reading(ops::Read<SpareTail<A>>),
}

impl<A: Allocator + 'static> OpModel for ReadToEnd<A> {
  type Item = BufResult<usize, Vec<u8, A>>;

  fn poll<'a>(&mut self, mut cx: Cx<'a>) -> Step<'a, Self::Item> {
    loop {
      let mut buf = match &mut self.state {
        ReadToEndState::Idle(slot) => {
          slot.take().unwrap_or_else(|| unreachable!())
        }
        ReadToEndState::Reading(op) => {
          let (res, SpareTail(buf)) = crate::ready!(cx, *op);
          match res {
            Ok(0) => return Step::Done((Ok(self.read_total), buf), cx),
            Ok(n) => {
              self.read_total += n;
              buf
            }
            Err(err) => return Step::Done((Err(err), buf), cx),
          }
        }
      };
      if buf.len() == buf.capacity() {
        buf.reserve(DEFAULT_BUF_SIZE.min(8192));
      }
      self.state = ReadToEndState::Reading(ops::Read::new(
        self.reader.clone(),
        SpareTail(buf),
        None,
      ));
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::backend::Checked;
  use crate::backend::sys::OpMask;
  use crate::backend::testing::{POISON, ScriptedBackend};
  use crate::{Lio, LioOsExt};
  use alloc_crate::vec;

  #[test]
  fn write_all_read_exact_read_to_end_and_copy_handle_short_io_and_eof() {
    let backend = ScriptedBackend::new_in(crate::alloc::global());
    let lio = Lio::new_with_backend(Checked::new(backend.clone()), 8).unwrap();
    let fd = Handle::stdin();

    let w_rx =
      write_all(&fd, vec![1u8, 2, 3, 4, 5]).with_lio(&lio).send_local();
    backend.complete_ok(backend.in_flight()[0], 2);
    lio.try_run().unwrap();
    backend.complete_ok(backend.in_flight()[0], 3);
    let (w_res, w_buf) = w_rx.recv().unwrap();
    w_res.unwrap();
    assert_eq!(w_buf, [1, 2, 3, 4, 5]);

    let r_rx =
      read_exact(&fd, Vec::<u8>::with_capacity(5)).with_lio(&lio).send_local();
    backend.complete_ok(backend.in_flight()[0], 2);
    lio.try_run().unwrap();
    backend.complete_ok(backend.in_flight()[0], 3);
    let (r_res, r_buf) = r_rx.recv().unwrap();
    r_res.unwrap();
    assert_eq!(r_buf, [POISON; 5]);

    let eof_rx =
      read_exact(&fd, Vec::<u8>::with_capacity(4)).with_lio(&lio).send_local();
    backend.complete_ok(backend.in_flight()[0], 2);
    lio.try_run().unwrap();
    backend.complete_ok(backend.in_flight()[0], 0);
    let (eof_res, partial) = eof_rx.recv().unwrap();
    assert_eq!(eof_res.unwrap_err().kind(), crate::ErrorKind::UnexpectedEof);
    assert_eq!(partial.len(), 2);

    let end_rx = read_to_end(&fd, Vec::new()).with_lio(&lio).send_local();
    backend.complete_ok(backend.in_flight()[0], 3);
    lio.try_run().unwrap();
    backend.complete_ok(backend.in_flight()[0], 0);
    let (end_res, end_buf) = end_rx.recv().unwrap();
    assert_eq!(end_res.unwrap(), 3);
    assert_eq!(end_buf.len(), 3);

    let c_rx = copy_n(&fd, &Handle::stdout(), 6).with_lio(&lio).send_local();
    backend.complete_ok(backend.in_flight()[0], 4);
    lio.try_run().unwrap();
    for id in backend.in_flight() {
      let meta = backend.op_meta(id).unwrap();
      let n = if meta.mask == OpMask::READ { 2 } else { 4 };
      backend.complete_ok(id, n);
    }
    lio.try_run().unwrap();
    backend.complete_ok(backend.in_flight()[0], 2);
    assert_eq!(c_rx.recv().unwrap().unwrap(), 6);
  }
}
