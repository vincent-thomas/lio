//! Byte streams between the guest and lio.
//!
//! A guest's read names a range of its own memory. On a [`crate::Store`]
//! that range is the lio operation's buffer ([`crate::lend`]), so the
//! kernel fills it directly.
//!
//! A guest's write is the same the other way: the kernel reads the bytes
//! from the guest's range.
//!
//! A stream the guest got from the host and handed to another host function
//! has no guest range at either end. Its reads and writes keep a host
//! buffer and one copy. [`Origin`] tells the two apart for a write.

use std::any::{Any, TypeId};
use std::cell::Cell;
use std::future::Future;
use std::io;
use std::mem::MaybeUninit;
use std::pin::Pin;
use std::rc::Rc;
use std::task::{Context, Poll};

use lio::api::ops::{Read, Recv, Send as SendOp, Stat as StatOp, Write};
use lio::model::{Cx, OpModel, Step};
use lio::sync::{Either, select};
use lio::{ErrorStdExt, Handle, Io, IoGlobalExt, Task, api};
use wasmtime::component::{
  Destination, ReadBuffer, Source, StreamConsumer, StreamProducer,
  StreamResult, WriteBuffer,
};
use wasmtime::{AsContextMut, StoreContextMut};

use crate::bindings::wasi::filesystem::types::ErrorCode as FsError;
use crate::gather::{GATHER, Gathered, GatheredRef};
use crate::io::{Guess, Op, lio_fs_error, op};
use crate::lend::{LendingRef, Lent, Stat, StreamLease, bump};
use crate::local::{IoHandle, Local};

/// The most one operation reads or writes.
const MAX_IO: usize = 1 << 20;

pub(crate) use crate::status::Status;
use crate::status::{Ends, Sender, channel};

/// Where a [`ByteReader`] reads from.
pub(crate) enum ReadFrom {
  /// A file, from this offset on.
  File(IoHandle, u64),
  /// A pipe or terminal: wherever its cursor is.
  Cursor(IoHandle),
  /// A connected socket.
  Socket(IoHandle),
}

enum Reading {
  /// Into the guest's own range.
  Lent,
  Read(Box<Op<Read<Vec<u8>>>>),
  Recv(Box<Op<Recv<Vec<u8>>>>),
}

/// The host end of a `stream<u8>` the guest reads.
pub(crate) struct ByteReader<E: Ends> {
  from: ReadFrom,
  /// Bytes read and not yet given to the guest are `buf[given..]`.
  buf: Vec<u8>,
  given: usize,
  /// The read in flight. It outlives a cancelled guest read, so nothing it
  /// reads is lost: the next guest read gets it.
  reading: Option<Reading>,
  /// Tells the guest how the stream ended. Gone once it has.
  status: Option<Sender<E>>,
  error: fn(&io::Error) -> E,
  /// Runs when the guest drops its end.
  on_drop: fn(&IoHandle),
  /// Present on a [`crate::Store`]: guest ranges may be lent to lio.
  lending: Option<LendingRef>,
  /// The lease its reads into guest memory go through, made by the first.
  lease: StreamLease,
  /// Whether reads here have been finishing as soon as they are submitted.
  guess: Guess,
  /// The read in flight was submitted as it started.
  tried: bool,
}

impl<E: Ends> ByteReader<E> {
  pub(crate) fn new(
    from: ReadFrom,
    error: fn(&io::Error) -> E,
    on_drop: fn(&IoHandle),
    lending: Option<LendingRef>,
  ) -> (Self, Status<E>) {
    let (status, ended) = channel();
    let guess = match &from {
      // A file's data is usually there. A peer's has to arrive.
      ReadFrom::File(..) => Guess::default(),
      ReadFrom::Cursor(_) | ReadFrom::Socket(_) => Guess::waits(),
    };
    let reader = Self {
      lending,
      lease: StreamLease::default(),
      guess,
      tried: false,
      from,
      buf: Vec::new(),
      given: 0,
      reading: None,
      status: Some(status),
      error,
      on_drop,
    };
    (reader, ended)
  }

  /// Ends the stream, with `how` as its status. Later reads find it
  /// ended.
  pub(crate) fn end(&mut self, how: Result<(), E>) {
    if let Some(status) = self.status.take() {
      status.send(how);
    }
  }

  fn resource(&self) -> &IoHandle {
    match &self.from {
      ReadFrom::File(resource, _)
      | ReadFrom::Cursor(resource)
      | ReadFrom::Socket(resource) => resource,
    }
  }
}

impl<E: Ends> Drop for ByteReader<E> {
  fn drop(&mut self) {
    if let (Some(Reading::Lent), Some(lease)) =
      (&self.reading, self.lease.get())
    {
      lease.cancel();
    }
    self.end(Ok(()));
    (self.on_drop)(self.resource());
  }
}

/// A reusable byte buffer handed to wasmtime for host-to-host streams.
///
/// Unlike [`wasmtime::component::Destination::as_direct`], handing this to
/// [`Destination::set_buffer`] neither zero-fills nor copies the bytes, and
/// [`Destination::take_buffer`] hands the allocation back once the consumer
/// has read it.
#[derive(Default)]
pub(crate) struct ByteBuf {
  buf: Vec<u8>,
  pos: usize,
}

impl ByteBuf {
  fn from_vec(buf: Vec<u8>) -> Self {
    Self { buf, pos: 0 }
  }

  fn into_empty_vec(mut self) -> Vec<u8> {
    self.buf.clear();
    self.buf
  }
}

// SAFETY: `self.buf[self.pos..]` holds fully initialized `u8` values.
unsafe impl WriteBuffer<u8> for ByteBuf {
  fn remaining(&self) -> &[u8] {
    &self.buf[self.pos..]
  }

  fn skip(&mut self, count: usize) {
    assert!(count <= self.remaining().len());
    self.pos += count;
  }

  fn take(&mut self, count: usize, fun: &mut dyn FnMut(&[MaybeUninit<u8>])) {
    assert!(count <= self.remaining().len());
    let start = self.pos;
    self.pos += count;
    // SAFETY: `MaybeUninit<u8>` has the same layout as `u8` and all bytes
    // in `self.buf[start..self.pos]` are initialized.
    let slice = unsafe {
      std::slice::from_raw_parts(
        self.buf.as_ptr().add(start).cast::<MaybeUninit<u8>>(),
        count,
      )
    };
    fun(slice);
  }
}

/// An idle file-backed [`ByteReader`], extracted via
/// [`StreamProducer::try_into`] so file-to-file streams copy directly through
/// lio without copying bytes through wasmtime's pipe buffer.
pub(crate) struct FileSource<E: Ends> {
  pub(crate) file: IoHandle,
  pub(crate) offset: u64,
  pub(crate) status: Sender<E>,
}

struct FileCopy {
  from: Handle,
  from_offset: u64,
  to: Handle,
  to_offset: u64,
  reading: Option<Io<Read<Vec<u8>>>>,
  writing: Option<Io<Write<Vec<u8>>>>,
  queued_write: Option<Vec<u8>>,
  spare: Option<Vec<u8>>,
  read_done: Option<Result<(), FsError>>,
  done: bool,
  read_status: Option<Sender<FsError>>,
  write_status: Option<Sender<FsError>>,
}

impl FileCopy {
  fn recycle_buf(&mut self, buf: Vec<u8>) {
    if self.read_done.is_none() && self.spare.is_none() {
      self.spare = Some(buf);
    } else {
      crate::gather::return_buf(buf);
    }
  }

  fn finish(&mut self, read: Result<(), FsError>, write: Result<(), FsError>) {
    self.done = true;
    self.reading = None;
    self.writing = None;
    if let Some(buf) = self.queued_write.take() {
      crate::gather::return_buf(buf);
    }
    if let Some(buf) = self.spare.take() {
      crate::gather::return_buf(buf);
    }
    if let Some(status) = self.read_status.take() {
      status.send(read);
    }
    if let Some(status) = self.write_status.take() {
      status.send(write);
    }
  }
}

impl Drop for FileCopy {
  fn drop(&mut self) {
    self.reading = None;
    self.writing = None;
    if let Some(buf) = self.queued_write.take() {
      crate::gather::return_buf(buf);
    }
    if let Some(buf) = self.spare.take() {
      crate::gather::return_buf(buf);
    }
    if let Some(status) = self.read_status.take() {
      status.send(Ok(()));
    }
    if let Some(status) = self.write_status.take() {
      status.send(Ok(()));
    }
  }
}

impl OpModel for FileCopy {
  type Item = ();

  fn poll<'a>(&mut self, mut cx: Cx<'a>) -> Step<'a, ()> {
    if self.done {
      return Step::Done((), cx);
    }
    loop {
      if self.writing.is_none()
        && let Some(buf) = self.queued_write.take()
      {
        self.writing = Some(api::write_at(&self.to, buf, self.to_offset));
      }
      if self.read_done.is_none()
        && self.reading.is_none()
        && self.queued_write.is_none()
      {
        let buf = self
          .spare
          .take()
          .unwrap_or_else(|| crate::gather::take_buf_with_capacity(MAX_IO));
        self.reading = Some(api::read_at(&self.from, buf, self.from_offset));
      }
      if self.reading.is_none() && self.writing.is_none() {
        let read_res = self.read_done.take().unwrap_or(Ok(()));
        self.finish(read_res, Ok(()));
        return Step::Done((), cx);
      }

      match lio::ready!(cx, select((&mut self.writing, &mut self.reading))) {
        Either::Left((result, mut buf)) => match result {
          Ok(n) if n > 0 && n < buf.len() => {
            self.to_offset += n as u64;
            buf.drain(..n);
            self.writing = Some(api::write_at(&self.to, buf, self.to_offset));
          }
          Ok(n) if n == buf.len() => {
            self.to_offset += n as u64;
            buf.clear();
            self.recycle_buf(buf);
          }
          Ok(_) => {
            crate::gather::return_buf(buf);
            let err = lio_fs_error(lio::Error::write_zero());
            let read_res = self.read_done.take().unwrap_or(Ok(()));
            self.finish(read_res, Err(err));
            return Step::Done((), cx);
          }
          Err(error) => {
            crate::gather::return_buf(buf);
            let read_res = self.read_done.take().unwrap_or(Ok(()));
            self.finish(read_res, Err(lio_fs_error(error)));
            return Step::Done((), cx);
          }
        },
        Either::Right((result, buf)) => match result {
          Ok(0) => {
            crate::gather::return_buf(buf);
            self.read_done = Some(Ok(()));
          }
          Ok(n) => {
            self.from_offset += n as u64;
            if self.writing.is_none() {
              self.writing = Some(api::write_at(&self.to, buf, self.to_offset));
            } else {
              assert!(self.queued_write.is_none());
              self.queued_write = Some(buf);
            }
          }
          Err(error) => {
            crate::gather::return_buf(buf);
            self.read_done = Some(Err(lio_fs_error(error)));
          }
        },
      }
    }
  }
}

/// A direct file-to-file copy still in flight on lio. Dropping it stops the
/// copy so it cannot outlive its store.
pub(crate) struct CopyTask {
  done: Rc<Cell<bool>>,
  task: Option<Task>,
}

impl CopyTask {
  pub(crate) fn is_done(&self) -> bool {
    self.done.get()
  }
}

impl Drop for CopyTask {
  fn drop(&mut self) {
    if !self.done.get()
      && let Some(task) = self.task.take()
    {
      task.cancel();
    }
  }
}

/// Starts a direct file-to-file copy on lio and returns the writer's status
/// plus a cancellation guard if the copy did not finish synchronously.
pub(crate) fn copy_file(
  source: FileSource<FsError>,
  to: IoHandle,
  to_offset: u64,
) -> (Status<FsError>, Option<Local<CopyTask>>) {
  let (write_status, ended) = channel();
  let buf = crate::gather::take_buf_with_capacity(MAX_IO);
  let from = source.file.into_inner();
  let to = to.into_inner();
  let reading = Some(api::read_at(&from, buf, source.offset));
  let copy = FileCopy {
    from,
    from_offset: source.offset,
    to,
    to_offset,
    reading,
    writing: None,
    queued_write: None,
    spare: None,
    read_done: None,
    done: false,
    read_status: Some(source.status),
    write_status: Some(write_status),
  };
  let done = Rc::new(Cell::new(false));
  let finished = Rc::clone(&done);
  let task = Io::new(copy).on_global().when_done(move |()| finished.set(true));
  let active =
    (!done.get()).then(|| Local::new(CopyTask { done, task: Some(task) }));
  (ended, active)
}

impl<D, E: Ends + Send> StreamProducer<D> for ByteReader<E> {
  type Item = u8;
  type Buffer = ByteBuf;

  fn poll_produce<'a>(
    self: Pin<&mut Self>,
    cx: &mut Context<'_>,
    mut store: StoreContextMut<'a, D>,
    mut dst: Destination<'a, Self::Item, Self::Buffer>,
    finish: bool,
  ) -> Poll<wasmtime::Result<StreamResult>> {
    let me = self.get_mut();
    let wanted = dst.remaining(&mut store)?;
    // A read of nothing asks whether the stream is readable. Saying yes is
    // allowed: the read that follows waits. One that has ended, with
    // nothing left to give, says so.
    if wanted == Some(0) {
      let ended = me.status.is_none() && me.given == me.buf.len();
      return Poll::Ready(Ok(if ended {
        StreamResult::Dropped
      } else {
        StreamResult::Completed
      }));
    }

    // Host consumer: deliver bytes straight via `ByteBuf`, avoiding
    // `Destination::as_direct`'s zero-fill and copy.
    if wanted.is_none() {
      if me.given < me.buf.len() {
        let buf = std::mem::take(&mut me.buf);
        let pos = me.given;
        me.given = 0;
        dst.set_buffer(ByteBuf { buf, pos });
        return Poll::Ready(Ok(StreamResult::Completed));
      }
      if me.status.is_none() {
        return Poll::Ready(Ok(StreamResult::Dropped));
      }
      let starting = me.reading.is_none();
      if starting
        && matches!(me.from, ReadFrom::File(..))
        && crate::gather::poll_settled(cx).is_pending()
      {
        return if finish {
          Poll::Ready(Ok(StreamResult::Cancelled))
        } else {
          Poll::Pending
        };
      }
      if starting {
        let likely = me.guess.likely();
        me.tried = false;
        bump(Stat::ReadsCopied);
        let mut buf = std::mem::take(&mut me.buf);
        buf.clear();
        me.given = 0;
        if buf.capacity() < MAX_IO {
          let recycled = dst.take_buffer().into_empty_vec();
          buf = if recycled.capacity() >= MAX_IO {
            recycled
          } else {
            Vec::with_capacity(MAX_IO)
          };
        }
        me.reading = Some(match &me.from {
          ReadFrom::File(file, offset) => Reading::Read(Box::new(
            op(api::read_at(file, buf, *offset)).likely(likely),
          )),
          ReadFrom::Cursor(file) => {
            Reading::Read(Box::new(op(api::read(file, buf)).likely(likely)))
          }
          ReadFrom::Socket(socket) => Reading::Recv(Box::new(
            op(api::recv(socket, buf, None)).likely(likely),
          )),
        });
      }
      let polled = match &mut me.reading {
        Some(Reading::Read(read)) => read.poll_with_guess(cx, &mut me.guess),
        Some(Reading::Recv(recv)) => recv.poll_with_guess(cx, &mut me.guess),
        Some(Reading::Lent) | None => unreachable!("a host read was started"),
      };
      let (result, buf) = match polled {
        Poll::Ready(done) => done,
        Poll::Pending if finish => {
          return Poll::Ready(Ok(StreamResult::Cancelled));
        }
        Poll::Pending => return Poll::Pending,
      };
      me.reading = None;
      return match result {
        Ok(0) => {
          me.buf = buf;
          me.buf.clear();
          me.end(Ok(()));
          Poll::Ready(Ok(StreamResult::Dropped))
        }
        Ok(read) => {
          if let ReadFrom::File(_, offset) = &mut me.from {
            *offset += read as u64;
          }
          dst.set_buffer(ByteBuf::from_vec(buf));
          Poll::Ready(Ok(StreamResult::Completed))
        }
        Err(error) => {
          me.buf = buf;
          me.buf.clear();
          let io_err = error.into_io_error();
          let error = (me.error)(&io_err);
          me.end(Err(error));
          Poll::Ready(Ok(StreamResult::Dropped))
        }
      };
    }

    let size = wanted.unwrap_or(MAX_IO).min(MAX_IO);
    let mut direct = dst.as_direct(store, 0);

    if me.given == me.buf.len() {
      if me.status.is_none() {
        return Poll::Ready(Ok(StreamResult::Dropped));
      }
      let starting = me.reading.is_none();
      // A file is read with every gathered write in it.
      if starting
        && matches!(me.from, ReadFrom::File(..))
        && crate::gather::poll_settled(cx).is_pending()
      {
        return if finish {
          Poll::Ready(Ok(StreamResult::Cancelled))
        } else {
          Poll::Pending
        };
      }
      if starting {
        let likely = me.guess.likely();
        me.tried = false;
        if let Some(lending) = &me.lending {
          // Only the range's address is kept: lio makes its own
          // reference to it, and this one must not be alive then.
          let room = direct.remaining()?;
          let len = room.len().min(MAX_IO);
          let room = room.as_mut_ptr();
          // SAFETY: `room` is the buffer of the guest read this poll is
          // for, on a `crate::Store`. Below, the read is reported over
          // only once the lease is `Ready`.
          let done = unsafe {
            match &me.from {
              ReadFrom::File(file, offset) => {
                lending.read(&mut me.lease, room, len, |buf| {
                  api::read_at(file, buf, *offset)
                })
              }
              ReadFrom::Cursor(file) => {
                lending
                  .read(&mut me.lease, room, len, |buf| api::read(file, buf))
              }
              ReadFrom::Socket(socket) => {
                lending.read(&mut me.lease, room, len, |buf| {
                  api::recv(socket, buf, None)
                })
              }
            }
          };
          if let Some(lent) = done {
            me.guess.record(true);
            return Poll::Ready(Ok(match lent {
              Lent::Done(Ok(0)) => {
                me.end(Ok(()));
                StreamResult::Dropped
              }
              Lent::Done(Ok(read)) => {
                direct.mark_written(read);
                if let ReadFrom::File(_, offset) = &mut me.from {
                  *offset += read as u64;
                }
                StreamResult::Completed
              }
              Lent::Done(Err(error)) => {
                let error = (me.error)(&error);
                me.end(Err(error));
                StreamResult::Dropped
              }
              Lent::Cancelled => StreamResult::Cancelled,
            }));
          }
          // One that did not finish as it started is given the chance to
          // finish within this call, and remembered with the store.
          me.tried = crate::exec::drive(likely);
          me.lease.track();
          me.reading = Some(Reading::Lent);
        } else {
          bump(Stat::ReadsCopied);
          let mut buf = std::mem::take(&mut me.buf);
          buf.clear();
          me.given = 0;
          if buf.capacity() < size {
            buf = Vec::with_capacity(size);
          }
          me.reading = Some(match &me.from {
            ReadFrom::File(file, offset) => Reading::Read(Box::new(
              op(api::read_at(file, buf, *offset)).likely(likely),
            )),
            ReadFrom::Cursor(file) => {
              Reading::Read(Box::new(op(api::read(file, buf)).likely(likely)))
            }
            ReadFrom::Socket(socket) => Reading::Recv(Box::new(
              op(api::recv(socket, buf, None)).likely(likely),
            )),
          });
        }
      }
      let polled = match &mut me.reading {
        Some(Reading::Lent) => {
          let Some(lease) = me.lease.get() else {
            unreachable!("a read was lent with no lease");
          };
          // The guest's range is the kernel's until the lease says
          // otherwise, cancelled or not.
          let lent = lease.poll(cx, finish);
          if starting && me.tried {
            me.guess.record(lent.is_ready());
          }
          let lent = match lent {
            Poll::Ready(lent) => lent,
            Poll::Pending => return Poll::Pending,
          };
          me.reading = None;
          return Poll::Ready(Ok(match lent {
            Lent::Done(Ok(0)) => {
              me.end(Ok(()));
              StreamResult::Dropped
            }
            Lent::Done(Ok(read)) => {
              direct.mark_written(read);
              if let ReadFrom::File(_, offset) = &mut me.from {
                *offset += read as u64;
              }
              StreamResult::Completed
            }
            Lent::Done(Err(error)) => {
              let error = (me.error)(&error);
              me.end(Err(error));
              StreamResult::Dropped
            }
            Lent::Cancelled => StreamResult::Cancelled,
          }));
        }
        Some(Reading::Read(read)) => read.poll_with_guess(cx, &mut me.guess),
        Some(Reading::Recv(recv)) => recv.poll_with_guess(cx, &mut me.guess),
        None => unreachable!("a read was just started"),
      };
      let (result, buf) = match polled {
        Poll::Ready(done) => done,
        Poll::Pending if finish => {
          return Poll::Ready(Ok(StreamResult::Cancelled));
        }
        Poll::Pending => return Poll::Pending,
      };
      me.reading = None;
      me.buf = buf;
      me.given = 0;
      match result {
        Ok(0) => {
          me.buf.clear();
          me.end(Ok(()));
          return Poll::Ready(Ok(StreamResult::Dropped));
        }
        Ok(read) => {
          if let ReadFrom::File(_, offset) = &mut me.from {
            *offset += read as u64;
          }
        }
        Err(error) => {
          me.buf.clear();
          let io_err = error.into_io_error();
          let error = (me.error)(&io_err);
          me.end(Err(error));
          return Poll::Ready(Ok(StreamResult::Dropped));
        }
      }
    }

    let ready = &me.buf[me.given..];
    let room = direct.remaining()?;
    let count = room.len().min(ready.len());
    room[..count].copy_from_slice(&ready[..count]);
    direct.mark_written(count);
    me.given += count;
    Poll::Ready(Ok(StreamResult::Completed))
  }

  fn try_into(
    mut me: Pin<Box<Self>>,
    buffer: Self::Buffer,
    ty: TypeId,
  ) -> Result<Box<dyn Any>, (Pin<Box<Self>>, Self::Buffer)> {
    if ty == TypeId::of::<FileSource<E>>()
      && me.reading.is_none()
      && me.given == me.buf.len()
      && buffer.remaining().is_empty()
      && me.status.is_some()
      && let ReadFrom::File(ref file, offset) = me.from
    {
      let file = file.clone();
      let Some(status) = me.status.take() else {
        unreachable!("status was checked above");
      };
      return Ok(Box::new(FileSource { file, offset, status }));
    }
    Err((me, buffer))
  }
}

/// Where a [`ByteWriter`] writes to.
pub(crate) enum WriteTo {
  /// A file, from this offset on.
  File(IoHandle, u64),
  /// The end of a file, wherever that is when each write starts.
  Append(IoHandle),
  /// A pipe or terminal: wherever its cursor is.
  Cursor(IoHandle),
  /// A connected socket.
  Socket(IoHandle),
}

enum Writing {
  /// Finding the end of the file an append goes to.
  Size(Box<Op<StatOp>>),
  /// From the guest's own range.
  Lent,
  Write(Box<Op<Write<Vec<u8>>>>),
  Send(Box<Op<SendOp<Vec<u8>>>>),
}

/// Asks wasmtime whose bytes a write holds, without taking any.
///
/// wasmtime hands a consumer the writer's bytes without saying whether they
/// are in guest memory or in a host buffer, and only guest memory stays in
/// place for a whole operation. It does treat the two differently when
/// asked to move items into a [`ReadBuffer`]: a guest's are lifted out of
/// its memory and given to [`extend`](ReadBuffer::extend), and a host
/// buffer is passed to [`move_from`](ReadBuffer::move_from), which only a
/// host buffer can be. This buffer has room for one item and keeps none, so
/// asking consumes nothing.
#[derive(Default)]
struct Origin {
  lifted: bool,
  moved: bool,
}

impl ReadBuffer<u8> for Origin {
  fn extend<I: IntoIterator<Item = u8>>(&mut self, iter: I) {
    self.lifted |= iter.into_iter().next().is_some();
  }

  fn remaining_capacity(&self) -> usize {
    1
  }

  fn move_from(&mut self, _input: &mut dyn WriteBuffer<u8>, _count: usize) {
    self.moved = true;
  }
}

impl Origin {
  /// Whether the write in `src` is a guest's: `None` when it holds nothing
  /// to tell by. Only a byte lifted from guest memory says it is: anything
  /// else is treated as a host buffer, and copied.
  fn of<D>(
    src: &mut Source<'_, u8>,
    store: &mut StoreContextMut<'_, D>,
  ) -> wasmtime::Result<Option<bool>> {
    let mut origin = Origin::default();
    src.read(store, &mut origin)?;
    Ok(
      (origin.lifted || origin.moved).then_some(origin.lifted && !origin.moved),
    )
  }
}

/// The host end of a `stream<u8>` the guest writes.
pub(crate) struct ByteWriter<E: Ends> {
  to: WriteTo,
  /// The bytes of the write in flight, or spare capacity.
  buf: Vec<u8>,
  writing: Option<Writing>,
  status: Option<Sender<E>>,
  error: fn(&io::Error) -> E,
  /// Runs when the guest drops its end.
  on_drop: fn(&IoHandle),
  /// Present on a [`crate::Store`]: guest ranges may be lent to lio.
  lending: Option<LendingRef>,
  /// The lease its writes from guest memory go through, made by the first.
  lease: StreamLease,
  /// Whether the writes are a guest's, once a write has said. A stream's
  /// writer does not change: the guest that made it keeps its end, and a
  /// stream the host produces stays the host's. So [`Origin`] is asked
  /// once, not before every write.
  guest: Option<bool>,
  /// Whether writes here have been finishing as soon as they are
  /// submitted.
  guess: Guess,
  /// The write in flight was submitted as it started.
  tried: bool,
  /// A file's small writes, gathered into one system call
  /// ([`crate::gather`]). Made by the first.
  gathered: Option<GatheredRef>,
}

impl<E: Ends> ByteWriter<E> {
  pub(crate) fn new(
    to: WriteTo,
    error: fn(&io::Error) -> E,
    on_drop: fn(&IoHandle),
    lending: Option<LendingRef>,
  ) -> (Self, Status<E>) {
    let (status, ended) = channel();
    let writer = Self {
      lending,
      lease: StreamLease::default(),
      guest: None,
      guess: Guess::default(),
      tried: false,
      gathered: None,
      to,
      buf: Vec::new(),
      writing: None,
      status: Some(status),
      error,
      on_drop,
    };
    (writer, ended)
  }

  /// Ends the stream, with `how` as its status. Later writes find it
  /// ended.
  pub(crate) fn end(&mut self, how: Result<(), E>) {
    if let Some(status) = self.status.take() {
      status.send(how);
    }
  }

  fn resource(&self) -> &IoHandle {
    match &self.to {
      WriteTo::File(resource, _)
      | WriteTo::Append(resource)
      | WriteTo::Cursor(resource)
      | WriteTo::Socket(resource) => resource,
    }
  }

  fn fail(
    &mut self,
    error: &io::Error,
  ) -> Poll<wasmtime::Result<StreamResult>> {
    self.writing = None;
    let error = (self.error)(error);
    self.end(Err(error));
    Poll::Ready(Ok(StreamResult::Dropped))
  }
}

impl<E: Ends> Drop for ByteWriter<E> {
  fn drop(&mut self) {
    if let (Some(Writing::Lent), Some(lease)) =
      (&self.writing, self.lease.get())
    {
      lease.cancel();
    }
    // What was gathered is written first. The stream's status says how
    // that went, once it has.
    match (self.gathered.take(), self.status.take()) {
      (Some(gathered), Some(status)) => {
        let error = self.error;
        gathered.end(move |failed| {
          status.send(failed.map_or(Ok(()), |failed| Err(error(&failed))));
        });
      }
      // It failed already, and said so.
      (Some(gathered), None) => gathered.end(|_| {}),
      (None, Some(status)) => status.send(Ok(())),
      (None, None) => {}
    }
    (self.on_drop)(self.resource());
  }
}

enum StartedWrite {
  Done(io::Result<usize>),
  InFlight(Writing),
}

impl<E: Ends> ByteWriter<E> {
  /// Starts the write of `data`: from the guest's range if it is one, from
  /// a copy otherwise. An append has its file's size in `end`.
  fn start(&mut self, data: &[u8], end: Option<u64>) -> StartedWrite {
    let data = &data[..data.len().min(MAX_IO)];
    let likely = self.guess.likely();
    self.tried = false;
    if let (Some(true), Some(lending)) = (self.guest, &self.lending) {
      let stream = &mut self.lease;
      // Only the range's address is kept, as for a read.
      let (data, len) = (data.as_ptr(), data.len());
      // SAFETY: `data` is the buffer of the guest write this poll is for
      // (`Origin` said so), on a `crate::Store`. The write is reported over
      // only once the lease is `Ready`.
      let done = unsafe {
        match (&self.to, end) {
          (WriteTo::File(file, offset), _) => {
            lending
              .write(stream, data, len, |buf| api::write_at(file, buf, *offset))
          }
          (WriteTo::Append(file), Some(end)) => {
            lending
              .write(stream, data, len, |buf| api::write_at(file, buf, end))
          }
          (WriteTo::Append(file), None) => {
            return StartedWrite::InFlight(Writing::Size(Box::new(op(
              api::fstat(file),
            ))));
          }
          (WriteTo::Cursor(file), _) => {
            lending.write(stream, data, len, |buf| api::write(file, buf))
          }
          (WriteTo::Socket(socket), _) => {
            lending.write(stream, data, len, |buf| api::send(socket, buf, None))
          }
        }
      };
      if let Some(lent) = done {
        let result = match lent {
          Lent::Done(result) => result,
          Lent::Cancelled => Err(io::Error::from(io::ErrorKind::Interrupted)),
        };
        return StartedWrite::Done(result);
      }
      // One that did not finish as it started is given the chance to finish
      // within this call, and remembered with the store.
      self.tried = crate::exec::drive(likely);
      self.lease.track();
      return StartedWrite::InFlight(Writing::Lent);
    }
    if let (WriteTo::Append(file), None) = (&self.to, end) {
      return StartedWrite::InFlight(Writing::Size(Box::new(op(api::fstat(
        file,
      )))));
    }
    bump(Stat::WritesCopied);
    let mut buf = std::mem::take(&mut self.buf);
    buf.clear();
    buf.extend_from_slice(data);
    StartedWrite::InFlight(match (&self.to, end) {
      (WriteTo::File(file, offset), _) => Writing::Write(Box::new(
        op(api::write_at(file, buf, *offset)).likely(likely),
      )),
      (WriteTo::Append(file), end) => Writing::Write(Box::new(
        op(api::write_at(file, buf, end.unwrap_or(0))).likely(likely),
      )),
      (WriteTo::Cursor(file), _) => {
        Writing::Write(Box::new(op(api::write(file, buf)).likely(likely)))
      }
      (WriteTo::Socket(socket), _) => {
        Writing::Send(Box::new(op(api::send(socket, buf, None)).likely(likely)))
      }
    })
  }
}

impl<D, E: Ends + Send> StreamConsumer<D> for ByteWriter<E> {
  type Item = u8;

  fn poll_consume(
    self: Pin<&mut Self>,
    cx: &mut Context<'_>,
    mut store: StoreContextMut<D>,
    mut src: Source<Self::Item>,
    finish: bool,
  ) -> Poll<wasmtime::Result<StreamResult>> {
    let me = self.get_mut();
    if me.status.is_none() {
      return Poll::Ready(Ok(StreamResult::Dropped));
    }
    // A gathered write that failed is reported on the next write.
    if let Some(error) = me.gathered.as_ref().and_then(|g| g.take_error()) {
      return me.fail(&error);
    }
    if me.writing.is_none() {
      if let WriteTo::File(file, offset) = &mut me.to {
        let mut direct = src.reborrow().as_direct(store.as_context_mut());
        let data = direct.remaining()?;
        // A write of nothing asks whether the stream is writable.
        if data.is_empty() {
          return Poll::Ready(Ok(StreamResult::Completed));
        }
        if data.len() < GATHER {
          let gathered = me
            .gathered
            .get_or_insert_with(|| Gathered::new((**file).clone(), *offset));
          // The guest's write is over once its bytes are copied.
          if gathered.is_full(cx) {
            return if finish {
              Poll::Ready(Ok(StreamResult::Cancelled))
            } else {
              Poll::Pending
            };
          }
          let len = data.len();
          gathered.push(*offset, data);
          *offset += len as u64;
          direct.mark_read(len);
          return Poll::Ready(Ok(StreamResult::Completed));
        }
        // A large one goes straight from the guest, after what was
        // gathered.
        if let Some(gathered) = &me.gathered {
          gathered.flush();
        }
      }
      if me.guest.is_none() {
        me.guest = match me.lending {
          Some(_) => Origin::of(&mut src, &mut store)?,
          None => Some(false),
        };
      }
    }
    let mut src = src.as_direct(store);

    if me.writing.is_none() {
      let data = src.remaining()?;
      // A write of nothing asks whether the stream is writable.
      if data.is_empty() {
        return Poll::Ready(Ok(StreamResult::Completed));
      }
      // An append finds the end of the file, with every gathered write in
      // it.
      if matches!(me.to, WriteTo::Append(_))
        && crate::gather::poll_settled(cx).is_pending()
      {
        return if finish {
          Poll::Ready(Ok(StreamResult::Cancelled))
        } else {
          Poll::Pending
        };
      }
      match me.start(data, None) {
        StartedWrite::Done(Ok(written)) => {
          me.guess.record(true);
          src.mark_read(written);
          if let WriteTo::File(_, offset) = &mut me.to {
            *offset += written as u64;
          }
          return Poll::Ready(Ok(StreamResult::Completed));
        }
        StartedWrite::Done(Err(error)) => return me.fail(&error),
        StartedWrite::InFlight(writing) => {
          me.writing = Some(writing);
          if let (true, Some(Writing::Lent), Some(lease)) =
            (me.tried, &me.writing, me.lease.get())
          {
            let done = lease.is_done();
            me.guess.record(done);
          }
        }
      }
    }

    // A write that has started is not cancelled: its bytes may already be
    // on their way. `finish` waits for it like any other poll.
    loop {
      let result = match &mut me.writing {
        Some(Writing::Size(stat)) => match Pin::new(&mut **stat).poll(cx) {
          Poll::Ready(Ok(stat)) => {
            match me.start(src.remaining()?, Some(stat.size)) {
              StartedWrite::Done(result) => result,
              StartedWrite::InFlight(writing) => {
                me.writing = Some(writing);
                continue;
              }
            }
          }
          Poll::Ready(Err(error)) => {
            let io_err = error.into_io_error();
            return me.fail(&io_err);
          }
          Poll::Pending => return Poll::Pending,
        },
        Some(Writing::Lent) => {
          let Some(lease) = me.lease.get() else {
            unreachable!("a write was lent with no lease");
          };
          match lease.poll(cx, false) {
            Poll::Ready(Lent::Done(result)) => result,
            // Only a store being dropped stops a write.
            Poll::Ready(Lent::Cancelled) => {
              Err(io::Error::from(io::ErrorKind::Interrupted))
            }
            Poll::Pending => return Poll::Pending,
          }
        }
        Some(Writing::Write(write)) => {
          match write.poll_with_guess(cx, &mut me.guess) {
            Poll::Ready((result, buf)) => {
              me.buf = buf;
              result.map_err(ErrorStdExt::into_io_error)
            }
            Poll::Pending => return Poll::Pending,
          }
        }
        Some(Writing::Send(send)) => {
          match send.poll_with_guess(cx, &mut me.guess) {
            Poll::Ready((result, buf)) => {
              me.buf = buf;
              result.map_err(ErrorStdExt::into_io_error)
            }
            Poll::Pending => return Poll::Pending,
          }
        }
        None => unreachable!("a write was just started"),
      };
      me.writing = None;
      return match result {
        Ok(written) => {
          src.mark_read(written);
          if let WriteTo::File(_, offset) = &mut me.to {
            *offset += written as u64;
          }
          Poll::Ready(Ok(StreamResult::Completed))
        }
        Err(error) => me.fail(&error),
      };
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::exec::block_on;
  use crate::test_util::{TempDir, pipe};
  use lio::{HandleOsExt, Lio, LioOsExt};
  use std::fs::{File, OpenOptions};
  use std::os::fd::OwnedFd;
  use std::time::Duration;

  #[test]
  fn byte_buf_remaining_skip_take_and_recycle() {
    let empty = ByteBuf::default();
    assert!(empty.remaining().is_empty());

    let mut buf = ByteBuf::from_vec(b"abcdef".to_vec());
    assert_eq!(buf.remaining(), b"abcdef");

    buf.skip(2);
    assert_eq!(buf.remaining(), b"cdef");

    let mut taken = Vec::new();
    buf.take(3, &mut |slice| {
      for byte in slice {
        // SAFETY: `ByteBuf::take` yields initialized bytes from `self.buf`.
        taken.push(unsafe { byte.assume_init() });
      }
    });
    assert_eq!(taken, b"cde");
    assert_eq!(buf.remaining(), b"f");

    let recycled = buf.into_empty_vec();
    assert!(recycled.is_empty());
    assert!(recycled.capacity() >= 6);
  }

  #[test]
  fn origin_distinguishes_extend_move_from_and_empty() {
    let origin = Origin::default();
    assert_eq!(origin.remaining_capacity(), 1);
    assert!(!origin.lifted);
    assert!(!origin.moved);

    // Empty `extend` records nothing.
    let mut empty = Origin::default();
    ReadBuffer::extend(&mut empty, std::iter::empty::<u8>());
    assert_eq!(
      (empty.lifted || empty.moved).then_some(empty.lifted && !empty.moved),
      None
    );

    // Non-empty `extend` identifies guest memory.
    let mut lifted = Origin::default();
    ReadBuffer::extend(&mut lifted, [1u8]);
    assert_eq!(
      (lifted.lifted || lifted.moved).then_some(lifted.lifted && !lifted.moved),
      Some(true)
    );

    // `move_from` identifies a host buffer.
    let mut moved = Origin::default();
    let mut src = ByteBuf::from_vec(vec![1, 2, 3]);
    ReadBuffer::move_from(&mut moved, &mut src, 1);
    assert_eq!(
      (moved.lifted || moved.moved).then_some(moved.lifted && !moved.moved),
      Some(false)
    );
  }

  #[test]
  fn file_copy_offset_zero_nonzero_and_empty() {
    let dir = TempDir::new("stream-copy");
    let lio = Lio::new(64).unwrap();
    let _installed = lio::install_global(lio.clone());

    // Offset 0: full file copy.
    let src_path = dir.join("src.bin");
    let dst_path = dir.join("dst.bin");
    let payload: Vec<u8> = (0..150_000usize).map(|i| (i % 251) as u8).collect();
    std::fs::write(&src_path, &payload).unwrap();

    let src = Local::new(Handle::from_owned_fd(OwnedFd::from(
      File::open(&src_path).unwrap(),
    )));
    let dst = Local::new(Handle::from_owned_fd(OwnedFd::from(
      OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&dst_path)
        .unwrap(),
    )));
    let (read_tx, read_status) = channel::<FsError>();
    let (write_status, active) =
      copy_file(FileSource { file: src, offset: 0, status: read_tx }, dst, 0);
    let (r, w) =
      block_on(&lio, async { (read_status.await, write_status.await) })
        .unwrap();
    assert!(matches!(r, Ok(Ok(()))));
    assert!(matches!(w, Ok(Ok(()))));
    if let Some(task) = active {
      assert!(task.is_done());
    }
    assert_eq!(std::fs::read(&dst_path).unwrap(), payload);

    // Non-zero source and destination offsets.
    let src2_path = dir.join("src2.bin");
    let dst2_path = dir.join("dst2.bin");
    std::fs::write(&src2_path, b"01234hello world").unwrap();
    std::fs::write(&dst2_path, b"PREFIX:").unwrap();

    let src2 = Local::new(Handle::from_owned_fd(OwnedFd::from(
      File::open(&src2_path).unwrap(),
    )));
    let dst2 = Local::new(Handle::from_owned_fd(OwnedFd::from(
      OpenOptions::new().write(true).open(&dst2_path).unwrap(),
    )));
    let (read_tx, read_status) = channel::<FsError>();
    let (write_status, active) =
      copy_file(FileSource { file: src2, offset: 5, status: read_tx }, dst2, 7);
    let (r, w) =
      block_on(&lio, async { (read_status.await, write_status.await) })
        .unwrap();
    assert!(matches!(r, Ok(Ok(()))));
    assert!(matches!(w, Ok(Ok(()))));
    if let Some(task) = active {
      assert!(task.is_done());
    }
    assert_eq!(std::fs::read(&dst2_path).unwrap(), b"PREFIX:hello world");

    // Empty file copy.
    let empty_src = dir.join("empty_src.bin");
    let empty_dst = dir.join("empty_dst.bin");
    std::fs::write(&empty_src, b"").unwrap();
    let src3 = Local::new(Handle::from_owned_fd(OwnedFd::from(
      File::open(&empty_src).unwrap(),
    )));
    let dst3 = Local::new(Handle::from_owned_fd(OwnedFd::from(
      OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&empty_dst)
        .unwrap(),
    )));
    let (read_tx, read_status) = channel::<FsError>();
    let (write_status, _active) =
      copy_file(FileSource { file: src3, offset: 0, status: read_tx }, dst3, 0);
    let (r, w) =
      block_on(&lio, async { (read_status.await, write_status.await) })
        .unwrap();
    assert!(matches!(r, Ok(Ok(()))));
    assert!(matches!(w, Ok(Ok(()))));
    assert!(std::fs::read(&empty_dst).unwrap().is_empty());
  }

  #[test]
  fn file_copy_reports_read_and_write_errors() {
    let dir = TempDir::new("stream-copy-err");
    let lio = Lio::new(64).unwrap();
    let _installed = lio::install_global(lio.clone());

    // Read error on a directory fd.
    let dst_path = dir.join("dst.bin");
    let dir_res = Local::new(Handle::from_owned_fd(OwnedFd::from(
      File::open(dir.path()).unwrap(),
    )));
    let dst = Local::new(Handle::from_owned_fd(OwnedFd::from(
      OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&dst_path)
        .unwrap(),
    )));
    let (read_tx, read_status) = channel::<FsError>();
    let (write_status, _active) = copy_file(
      FileSource { file: dir_res, offset: 0, status: read_tx },
      dst,
      0,
    );
    let (r, w) =
      block_on(&lio, async { (read_status.await, write_status.await) })
        .unwrap();
    assert!(matches!(r, Ok(Err(FsError::IsDirectory))));
    assert!(matches!(w, Ok(Ok(()))));

    // Write error on a read-only destination fd.
    let src_path = dir.join("src.bin");
    let ro_path = dir.join("ro.bin");
    std::fs::write(&src_path, b"some bytes").unwrap();
    std::fs::write(&ro_path, b"").unwrap();
    let src = Local::new(Handle::from_owned_fd(OwnedFd::from(
      File::open(&src_path).unwrap(),
    )));
    let ro_dst = Local::new(Handle::from_owned_fd(OwnedFd::from(
      File::open(&ro_path).unwrap(),
    )));
    let (read_tx, read_status) = channel::<FsError>();
    let (write_status, _active) = copy_file(
      FileSource { file: src, offset: 0, status: read_tx },
      ro_dst,
      0,
    );
    let (r, w) =
      block_on(&lio, async { (read_status.await, write_status.await) })
        .unwrap();
    assert!(matches!(r, Ok(Ok(()))));
    assert!(matches!(w, Ok(Err(FsError::BadDescriptor))));
  }

  #[test]
  fn copy_task_drop_cancels_blocked_pipe_without_hanging() {
    let (rd_fd, _wr_fd) = pipe();
    let rd = Handle::from_owned_fd(rd_fd);
    let lio = Lio::new(32).unwrap();
    let _installed = lio::install_global(lio.clone());

    let done = Rc::new(Cell::new(false));
    let finished = Rc::clone(&done);
    let task = api::read(&rd, Vec::<u8>::with_capacity(64))
      .on_global()
      .when_done(move |_| finished.set(true));
    let copy_task = CopyTask { done: Rc::clone(&done), task: Some(task) };

    lio.try_run().unwrap();
    assert!(!copy_task.is_done());

    // Dropping `CopyTask` cancels the in-flight operation; draining `lio` must
    // return cleanly without hanging.
    drop(copy_task);
    lio.run_timeout(Duration::from_millis(50)).unwrap();
    assert!(!done.get());
  }

  fn poll_status<E: Ends>(status: &mut Status<E>) -> Poll<Result<(), E>> {
    let mut cx = Context::from_waker(std::task::Waker::noop());
    Pin::new(status).poll(&mut cx).map(|res| res.unwrap())
  }

  #[test]
  fn file_copy_overlaps_read_and_write_and_handles_partial_writes() {
    use lio::backend::testing::ScriptedBackend;

    let backend = ScriptedBackend::new_in(lio::alloc::global());
    let lio = Lio::new_with_backend(backend.clone(), 8).unwrap();
    let _guard = lio::install_global(lio.clone());

    let (read_tx, mut read_status) = channel::<FsError>();
    let source = FileSource {
      file: Local::new(Handle::stdin()),
      offset: 0,
      status: read_tx,
    };
    let (mut write_status, active) =
      copy_file(source, Local::new(Handle::stdout()), 0);
    assert!(active.is_some());

    // First read is in flight.
    let r1 = backend.in_flight();
    assert_eq!(r1.len(), 1);
    backend.complete_ok(r1[0], 10);
    lio.try_run().unwrap();

    // Both write_at(0) and overlapped read_at(10) are in flight together!
    let both = backend.in_flight();
    assert_eq!(both.len(), 2, "read_at(N+1) must overlap write_at(N)");
    let (w1, r2) = (both[0], both[1]);

    // Partial write (4 of 10 bytes): triggers remainder write while r2 stays in flight.
    backend.complete_ok(w1, 4);
    lio.try_run().unwrap();
    let in_flight = backend.in_flight();
    assert_eq!(in_flight.len(), 2);
    let w1_rest = in_flight.into_iter().find(|&id| id != r2).unwrap();

    // r2 hits EOF while w1_rest is still in flight.
    backend.complete_ok(r2, 0);
    lio.try_run().unwrap();
    assert!(poll_status(&mut read_status).is_pending());
    assert!(poll_status(&mut write_status).is_pending());

    // Finishing the remainder write completes both statuses.
    backend.complete_ok(w1_rest, 6);
    lio.try_run().unwrap();
    assert!(matches!(poll_status(&mut read_status), Poll::Ready(Ok(()))));
    assert!(matches!(poll_status(&mut write_status), Poll::Ready(Ok(()))));
    assert!(active.unwrap().is_done());

    // Pooled 1 MiB buffer was returned for reuse.
    let reused = crate::gather::take_buf();
    assert!(reused.capacity() >= MAX_IO);
    crate::gather::return_buf(reused);
  }

  #[test]
  fn file_copy_reports_read_error_after_in_flight_write_completes() {
    use lio::backend::testing::ScriptedBackend;

    let backend = ScriptedBackend::new_in(lio::alloc::global());
    let lio = Lio::new_with_backend(backend.clone(), 8).unwrap();
    let _guard = lio::install_global(lio.clone());

    let (read_tx, mut read_status) = channel::<FsError>();
    let source = FileSource {
      file: Local::new(Handle::stdin()),
      offset: 0,
      status: read_tx,
    };
    let (mut write_status, _active) =
      copy_file(source, Local::new(Handle::stdout()), 0);

    let r1 = backend.in_flight()[0];
    backend.complete_ok(r1, 8);
    lio.try_run().unwrap();

    let both = backend.in_flight();
    assert_eq!(both.len(), 2);
    let (w1, r2) = (both[0], both[1]);

    // Second read fails while first write is still in flight.
    backend
      .complete_err(r2, lio::Error::from_os(lio::ErrorKind::Other, libc::EIO));
    lio.try_run().unwrap();
    assert!(poll_status(&mut read_status).is_pending());

    // Once first write completes, read_status receives Err(Io) and write_status receives Ok.
    backend.complete_ok(w1, 8);
    lio.try_run().unwrap();
    assert!(matches!(
      poll_status(&mut read_status),
      Poll::Ready(Err(FsError::Io))
    ));
    assert!(matches!(poll_status(&mut write_status), Poll::Ready(Ok(()))));
  }

  #[test]
  fn file_copy_reports_write_error_and_cancels_in_flight_read() {
    use lio::backend::testing::ScriptedBackend;

    let backend = ScriptedBackend::new_in(lio::alloc::global());
    let lio = Lio::new_with_backend(backend.clone(), 8).unwrap();
    let _guard = lio::install_global(lio.clone());

    let (read_tx, mut read_status) = channel::<FsError>();
    let source = FileSource {
      file: Local::new(Handle::stdin()),
      offset: 0,
      status: read_tx,
    };
    let (mut write_status, _active) =
      copy_file(source, Local::new(Handle::stdout()), 0);

    let r1 = backend.in_flight()[0];
    backend.complete_ok(r1, 8);
    lio.try_run().unwrap();

    let both = backend.in_flight();
    assert_eq!(both.len(), 2);
    let (w1, r2) = (both[0], both[1]);

    // Write fails: must fail write_status immediately and cancel r2.
    backend.complete_err(
      w1,
      lio::Error::from_os(lio::ErrorKind::StorageFull, libc::ENOSPC),
    );
    lio.try_run().unwrap();
    assert!(matches!(poll_status(&mut read_status), Poll::Ready(Ok(()))));
    assert!(matches!(
      poll_status(&mut write_status),
      Poll::Ready(Err(FsError::InsufficientSpace))
    ));
    assert!(backend.cancelled().contains(&r2));
    backend.complete_err(r2, lio::Error::cancelled());
    lio.try_run().unwrap();
  }

  #[test]
  fn op_poll_with_guess_backs_off_when_driven_op_stays_pending() {
    use lio::backend::testing::ScriptedBackend;

    let backend = ScriptedBackend::new_in(lio::alloc::global());
    let lio = Lio::new_with_backend(backend.clone(), 8).unwrap();
    let _guard = lio::install_global(lio.clone());

    let mut guess = Guess::default();
    assert!(guess.likely());

    let res = crate::exec::block_on(&lio, async {
      let mut fut = op(api::nop()).likely(true);
      let mut cx = Context::from_waker(std::task::Waker::noop());
      // First poll submits + calls exec::drive(true), stays pending -> records miss.
      assert!(fut.poll_with_guess(&mut cx, &mut guess).is_pending());
      // Next call to `likely()` must now back off!
      assert!(!guess.likely());
      // Complete the nop so block_on finishes cleanly.
      backend.complete_all(Ok(0));
      fut.await
    });
    assert!(res.unwrap().is_ok());
  }
}
