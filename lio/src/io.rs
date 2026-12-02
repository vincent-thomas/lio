//! I/O helper functions for common operations.
//!
//! This module provides helper functions for general I/O operations
//! that work across different resource types (files, sockets, pipes, etc.).
//!
//! For file-specific helpers like `read_to_string` and `write_all`,
//! see the file APIs exposed by lio's higher-level resource types.
//!
//! # Examples
//!
//! ## Copy between resources
//!
//! ```rust,no_run
//! use lio::{io, api::resource::Resource};
//!
//! async fn example() -> std::io::Result<()> {
//!     let src = Resource::stdin();
//!     let dst = Resource::stdout();
//!     let bytes_copied = io::copy(&src, &dst).await?;
//!     println!("Copied {} bytes", bytes_copied);
//!     Ok(())
//! }
//! ```

use std::io;

use crate::BufResult;
use crate::alloc::AllocHandle;
use crate::api::{
  io::Io,
  resource::{AsResource, Resource},
};
use crate::backend::op::{Op, RawBuf, RawBufMut, ReadFlags, WriteFlags};
use crate::model::{Cx, OpModel, Step, Ticket};
use crate::registration::Regions;

/// Default buffer size for I/O operations (64 KB).
const DEFAULT_BUF_SIZE: usize = 64 * 1024;

/// Copies all data from reader to writer.
///
/// Returns the total number of bytes copied.
///
/// # Examples
///
/// ```rust,no_run
/// use lio::{io, api::resource::Resource};
///
/// async fn example() -> std::io::Result<()> {
///     let src = Resource::stdin();
///     let dst = Resource::stdout();
///     let bytes = io::copy(&src, &dst).await?;
///     println!("Copied {} bytes", bytes);
///     Ok(())
/// }
/// ```
pub fn copy(reader: &impl AsResource, writer: &impl AsResource) -> Io<Copy> {
  Io::from_op(Copy::new_with_limit(
    reader.as_resource().clone(),
    writer.as_resource().clone(),
    u64::MAX,
  ))
}

/// Copies up to `limit` bytes from reader to writer.
///
/// Returns the total number of bytes copied (may be less than `limit` if EOF reached).
///
/// # Examples
///
/// ```rust,no_run
/// use lio::{io, api::resource::Resource};
///
/// async fn example() -> std::io::Result<()> {
///     let src = Resource::stdin();
///     let dst = Resource::stdout();
///     let bytes = io::copy_n(&src, &dst, 1024 * 1024).await?;
///     println!("Copied {} bytes", bytes);
///     Ok(())
/// }
/// ```
pub fn copy_n(
  reader: &impl AsResource,
  writer: &impl AsResource,
  limit: u64,
) -> Io<Copy> {
  Io::from_op(Copy::new_with_limit(
    reader.as_resource().clone(),
    writer.as_resource().clone(),
    limit,
  ))
}

/// Copies from one resource to another, reading the next chunk while the
/// one before it is being written.
///
/// At most one read and one write are in flight, so bytes arrive in order.
/// A chunk that has been read waits until the write before it is done, and
/// no further read starts while one is waiting: the copy holds two buffers.
pub struct Copy {
  reader: Resource,
  writer: Resource,
  /// Bytes read so far. Never past `limit`.
  read: u64,
  limit: u64,
  /// The reader reported its end.
  eof: bool,
  reading: Option<Ticket<BufResult<usize, Vec<u8, AllocHandle>>>>,
  writing: Option<Ticket<BufResult<usize, Vec<u8, AllocHandle>>>>,
  /// A chunk read while the one before it was still being written.
  ready: Option<Vec<u8, AllocHandle>>,
  /// An empty buffer for the next read.
  spare: Option<Vec<u8, AllocHandle>>,
}

impl Copy {
  fn new_with_limit(reader: Resource, writer: Resource, limit: u64) -> Self {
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

  fn write_zero() -> io::Error {
    io::Error::new(io::ErrorKind::WriteZero, "write returned 0")
  }

  fn start_read(
    &mut self,
    cx: &mut Cx<'_>,
  ) -> Ticket<BufResult<usize, Vec<u8, AllocHandle>>> {
    let len = (self.limit - self.read).min(DEFAULT_BUF_SIZE as u64) as usize;
    let buf = match self.spare.take() {
      Some(buf) => buf,
      None => Vec::with_capacity_in(len, cx.lio().alloc_handle()),
    };
    let cap = len.min(buf.capacity());
    cx.submit_lending(
      (self.reader.clone(), Some(buf), cap),
      |(file, buf, cap), regions: &mut Regions<RawBufMut<'static>>| {
        let Some(buf) = buf.as_mut() else {
          unreachable!("copy read buffer missing");
        };
        // SAFETY: `buf` stays pinned in the registration until completion and
        // `cap <= buf.capacity()`.
        let raw = unsafe { RawBufMut::from_raw_parts(buf.as_mut_ptr(), *cap) };
        regions.lend(std::iter::once(raw));
        // SAFETY: `action_lent!` prevents dropping the alias while `file` lives.
        let fd = unsafe { file.alias() };
        action_lent!(Op::Read {
          fd,
          iovecs: regions.as_ptr().cast(),
          iov_count: regions.count(),
          offset: None,
          flags: ReadFlags::empty(),
        })
      },
      |(_, buf, cap), _, done| {
        let Some(mut buf) = buf.take() else {
          unreachable!("copy read buffer missing");
        };
        let result = done.count().inspect(|&written| {
          assert!(written <= *cap, "copy read exceeded capped buffer");
          // SAFETY: the backend initialized `written <= *cap <= buf.capacity()` bytes.
          unsafe { buf.set_len(written) };
        });
        (result, buf)
      },
    )
  }

  fn start_write(
    &self,
    chunk: Vec<u8, AllocHandle>,
    cx: &mut Cx<'_>,
  ) -> Ticket<BufResult<usize, Vec<u8, AllocHandle>>> {
    cx.submit_lending(
      (self.writer.clone(), Some(chunk)),
      |(file, buf), regions: &mut Regions<RawBuf<'static>>| {
        let Some(buf) = buf.as_ref() else {
          unreachable!("copy write buffer missing");
        };
        // SAFETY: `buf` stays pinned in the registration until completion.
        let raw =
          unsafe { RawBuf::from_raw_parts(buf.as_ptr().cast_mut(), buf.len()) };
        regions.lend(std::iter::once(raw));
        // SAFETY: `action_lent!` prevents dropping the alias while `file` lives.
        let fd = unsafe { file.alias() };
        action_lent!(Op::Write {
          fd,
          iovecs: regions.as_ptr().cast(),
          iov_count: regions.count(),
          offset: None,
          flags: WriteFlags::empty(),
        })
      },
      |(_, buf), _, done| {
        let Some(buf) = buf.take() else {
          unreachable!("copy write buffer missing");
        };
        (done.count(), buf)
      },
    )
  }
}

impl OpModel for Copy {
  type Item = io::Result<u64>;

  fn poll(&mut self, cx: &mut Cx<'_>) -> Step<Self::Item> {
    // Bounded by the source's chunks: a pass with no progress returns.
    loop {
      // Something finished or started: go around again, so that what
      // started is submitted and what it unblocked can start.
      let mut progressed = false;

      // The write goes first: on a driver with one free slot, what was
      // read is written before more is read.
      if let Some(write) = &mut self.writing
        && let Step::Done(done) = write.poll(cx)
      {
        self.writing = None;
        progressed = true;
        match done {
          (Ok(0), _chunk) => return Step::Done(Err(Self::write_zero())),
          (Ok(written), mut chunk) if written < chunk.len() => {
            let remaining = chunk.len() - written;
            chunk.copy_within(written.., 0);
            chunk.truncate(remaining);
            self.writing = Some(self.start_write(chunk, cx));
          }
          (Ok(_), mut chunk) => {
            chunk.clear();
            // The other buffer is with the reader, or waiting in `ready`.
            self.spare.get_or_insert(chunk);
          }
          (Err(err), _chunk) => return Step::Done(Err(err)),
        }
      }

      if let Some(read) = &mut self.reading
        && let Step::Done(done) = read.poll(cx)
      {
        self.reading = None;
        progressed = true;
        match done {
          (Ok(0), buf) => {
            self.eof = true;
            self.spare = Some(buf);
          }
          (Ok(n), buf) => {
            self.read += n as u64;
            self.ready = Some(buf);
          }
          (Err(err), _buf) => return Step::Done(Err(err)),
        }
      }

      if self.writing.is_none()
        && let Some(chunk) = self.ready.take()
      {
        self.writing = Some(self.start_write(chunk, cx));
        progressed = true;
      }

      let more = !self.eof && self.read < self.limit;
      if more && self.reading.is_none() && self.ready.is_none() {
        self.reading = Some(self.start_read(cx));
        progressed = true;
      }

      if self.reading.is_none() && self.writing.is_none() && !more {
        return Step::Done(Ok(self.read));
      }
      if !progressed {
        return Step::Pending;
      }
    }
  }
}
