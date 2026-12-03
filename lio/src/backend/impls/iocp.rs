//! Windows I/O completion port (IOCP) backend.
//!
//! # Execution model
//!
//! - Socket I/O (`Read`/`Write` on sockets, `Recv`, `Send`, `Accept`, and
//!   `Connect` to IP addresses) is submitted as overlapped I/O as it
//!   is pushed and completes through the port. Each in-flight operation owns
//!   a boxed [`Overlapped`] whose first field is the `OVERLAPPED` handed to
//!   the kernel, so the completion entry leads straight back to its state.
//! - Everything else (files, path operations, socket setup) runs
//!   synchronously as it is pushed; its completion is surfaced on the next
//!   `wait()`, matching the readiness backends.
//!
//! # Errors
//!
//! Failures complete with the negated Win32/Winsock error code, which is what
//! `io::Error::from_raw_os_error` expects on Windows.

use std::collections::HashSet;
use std::ffi::{CStr, OsStr, OsString};
use std::fs::{self, File, OpenOptions};
use std::io;
use std::mem::{self, ManuallyDrop};
use std::os::windows::ffi::OsStringExt;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, IntoRawHandle};
use std::path::{Path, PathBuf};
use std::ptr::{self, NonNull};
#[cfg(test)]
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Once, mpsc};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use crate::alloc::{AllocHandle, Arena, try_vec_with_capacity_in};
use windows_sys::Win32::Foundation::{
  CloseHandle, ERROR_BROKEN_PIPE, ERROR_DIRECTORY, ERROR_HANDLE_EOF,
  ERROR_INVALID_PARAMETER, ERROR_IO_PENDING, ERROR_NO_UNICODE_TRANSLATION,
  ERROR_NOT_SUPPORTED, ERROR_OPERATION_ABORTED, FALSE, FILETIME, GetLastError,
  HANDLE, INVALID_HANDLE_VALUE, NO_ERROR, TRUE, WAIT_TIMEOUT,
};
use windows_sys::Win32::Media::{
  TIMERR_NOERROR, timeBeginPeriod, timeEndPeriod,
};
use windows_sys::Win32::Networking::WinSock as ws;
use windows_sys::Win32::Storage::FileSystem::{
  BY_HANDLE_FILE_INFORMATION, FILE_BASIC_INFO, FILE_END_OF_FILE_INFO,
  FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_TYPE_UNKNOWN,
  FILE_WRITE_ATTRIBUTES, FileBasicInfo, FileEndOfFileInfo, FlushFileBuffers,
  GetFileInformationByHandle, GetFileInformationByHandleEx, GetFileType,
  GetFinalPathNameByHandleW, ReadFile, SetFileInformationByHandle, SetFileTime,
  WriteFile,
};
use windows_sys::Win32::System::IO::{
  CancelIoEx, CancelSynchronousIo, CreateIoCompletionPort, GetOverlappedResult,
  GetQueuedCompletionStatusEx, OVERLAPPED, OVERLAPPED_ENTRY,
  PostQueuedCompletionStatus,
};

use crate::api::resource::Resource;
use crate::backend::impls::sockaddr::{
  SockLen, Storage, socket_addr_buf_from_storage, socket_addr_buf_to_storage,
  socket_addr_to_storage, socket_to_raw,
};
use crate::backend::native::CWD as CWD_HANDLE;
use crate::backend::op::{
  ByteSpan, DirEntryRef, FileStat, FileTime, FileTimeUpdate, FileType,
  LinkKind, MsgRecv, MsgSend, Op, OpFd, OpaqueDropFn, OpenFlags, RawBuf,
  RawBufMut, ReadDirResult, ReadFlags, RecvFlags, SendFlags, SetTimesTarget,
  ShutdownHow, SockDomain, SockProto, SockType, SocketAddrBuf,
  SocketAddrFamily, SpawnSpec, StatTarget, UnlinkKind, WriteFlags,
  is_valid_file_offset, is_valid_file_time,
};
use crate::backend::{Done, IoBackend, OpKey, PerOp, Queued, Started};

/// Completion key for wake-up packets posted by [`Iocp::notify`].
const NOTIFY_KEY: usize = usize::MAX;

/// Completion key for results posted by blocking-pool workers; the packet's
/// "overlapped" pointer is a `Box<BlockingDone>`.
const BLOCKING_KEY: usize = usize::MAX - 1;

/// Bytes `AcceptEx` needs for each of the local and remote addresses.
const ACCEPT_ADDR_LEN: usize = mem::size_of::<Storage>() + 16;

/// How many completion entries one `GetQueuedCompletionStatusEx` call reaps.
const ENTRIES_MAX: usize = 256;

type ConnectExFn = unsafe extern "system" fn(
  ws::SOCKET,
  *const ws::SOCKADDR,
  i32,
  *const std::ffi::c_void,
  u32,
  *mut u32,
  *mut OVERLAPPED,
) -> i32;

/// How long dropping the backend waits for cancelled operations to finish.
/// Cancelled socket operations report back at once; this only bounds I/O
/// the kernel is still busy with.
const DRAIN_GRACE: Duration = Duration::from_millis(500);

// Wrapped because cbindgen 0.29 panics on two-parameter `Vec` inside
// `#[repr(C)]` structs, even private cfg-gated ones.
struct WsaBufs(Vec<ws::WSABUF, AllocHandle>);

impl WsaBufs {
  fn new_in(alloc: AllocHandle) -> Self {
    Self(Vec::new_in(alloc))
  }

  fn from_iter_in(
    bufs: impl Iterator<Item = (*mut u8, usize)>,
    alloc: AllocHandle,
  ) -> Self {
    let mut out = Vec::new_in(alloc);
    out.extend(bufs.map(|(ptr, len)| ws::WSABUF {
      len: len.min(u32::MAX as usize) as u32,
      buf: ptr,
    }));
    Self(out)
  }

  fn as_ptr(&self) -> *const ws::WSABUF {
    self.0.as_ptr()
  }

  fn len(&self) -> usize {
    self.0.len()
  }
}

/// State for one in-flight overlapped operation.
///
/// `ov` must stay the first field: completion entries hand back a pointer to
/// it, which is cast back to the whole `Overlapped`.
#[repr(C)]
struct Overlapped {
  ov: OVERLAPPED,
  key: OpKey,
  socket: ws::SOCKET,
  /// Keeps the socket open until the kernel is done with this operation,
  /// even if the caller drops its last handle to it meanwhile.
  _resource: Resource,
  kind: AsyncKind,
  bufs: WsaBufs,
  flags: u32,
  addr: Storage,
  addr_len: i32,
  /// For a receive: the flags it was started with, to start it again.
  recv_flags: Option<u32>,
  /// The backend asked the kernel to stop this operation.
  cancelled: bool,
}

/// The `NTSTATUS` an `OVERLAPPED` holds once its operation was aborted.
const STATUS_CANCELLED: u32 = 0xC000_0120;

// Always stored inside a boxed `Overlapped`, so the variant size is moot.
#[allow(clippy::large_enum_variant)]
enum AsyncKind {
  /// Completes with the number of bytes transferred.
  Transfer,
  /// Like `Transfer`, and writes the sender address to `out`.
  RecvFrom {
    out: NonNull<SocketAddrBuf>,
  },
  Accept {
    accepted: ws::SOCKET,
    out: NonNull<SocketAddrBuf>,
    buf: [u8; 2 * ACCEPT_ADDR_LEN],
  },
  Connect,
}

impl Overlapped {
  fn new_in(
    key: OpKey,
    resource: &Resource,
    kind: AsyncKind,
    alloc: AllocHandle,
  ) -> Box<Self, AllocHandle> {
    Box::new_in(
      Self {
        // SAFETY: `OVERLAPPED` is plain old data; all-zero is its initial state.
        ov: unsafe { mem::zeroed() },
        key,
        socket: socket_of(resource),
        _resource: resource.clone(),
        kind,
        bufs: WsaBufs::new_in(alloc.clone()),
        flags: 0,
        // SAFETY: plain old data.
        addr: unsafe { mem::zeroed() },
        addr_len: mem::size_of::<Storage>() as i32,
        recv_flags: None,
        cancelled: false,
      },
      alloc,
    )
  }

  /// Whether the kernel aborted this operation without the backend having
  /// asked it to.
  ///
  /// Cancelling one receive makes Windows abort every receive queued on the
  /// same socket. The others were not cancelled: they are started again.
  fn aborted_with_another(&self) -> bool {
    !self.cancelled
      && self.recv_flags.is_some()
      // The status is the low half of the field on 64-bit Windows.
      && self.ov.Internal as u32 == STATUS_CANCELLED
  }
}

impl Drop for Overlapped {
  fn drop(&mut self) {
    if let AsyncKind::Accept { accepted, .. } = self.kind
      && accepted != ws::INVALID_SOCKET
    {
      // SAFETY: the accept socket is owned by this state until handed out.
      unsafe { ws::closesocket(accepted) };
    }
  }
}

/// An operation with no overlapped form, run on a pool worker.
struct BlockingJob {
  op: Op,
  key: OpKey,
}

// SAFETY: the op's raw pointers refer to op-model storage that stays alive
// until the job's key is reported, which happens on the port's thread after
// the worker posted its result. `Iocp::drop` waits for every worker before
// the op models can be freed (`Lio` drops its backend first).
unsafe impl Send for BlockingJob {}

/// A worker's result, posted back through the completion port.
struct BlockingDone {
  result: isize,
  /// The job that produced `result`. The port's thread reports it.
  key: OpKey,
}

/// Threads that run blocking operations (files, pipes, path operations,
/// process spawning) so they never stall the event loop. Results come back
/// through the completion port like any other completion.
struct BlockingPool {
  jobs: Option<mpsc::Sender<BlockingJob>>,
  workers: Vec<thread::JoinHandle<()>>,
  shutting_down: Arc<AtomicBool>,
}

impl BlockingPool {
  fn new(
    port: HANDLE,
    #[cfg(test)] refuse_posts: Arc<AtomicUsize>,
  ) -> io::Result<Self> {
    let (tx, rx) = mpsc::channel::<BlockingJob>();
    let rx = Arc::new(Mutex::new(rx));
    let shutting_down = Arc::new(AtomicBool::new(false));
    let threads =
      thread::available_parallelism().map_or(4, |n| n.get()).clamp(2, 8);
    let port = port as usize;
    let workers = (0..threads)
      .map(|i| {
        let rx = Arc::clone(&rx);
        let shutting_down = Arc::clone(&shutting_down);
        #[cfg(test)]
        let refuse_posts = Arc::clone(&refuse_posts);
        thread::Builder::new().name(format!("lio-iocp-blocking-{i}")).spawn(
          move || {
            worker_loop(
              port as HANDLE,
              &rx,
              &shutting_down,
              #[cfg(test)]
              &refuse_posts,
            )
          },
        )
      })
      .collect::<io::Result<Vec<_>>>()?;
    Ok(Self { jobs: Some(tx), workers, shutting_down })
  }

  /// Stops the workers, cancelling any blocked synchronous I/O, and waits
  /// for them so no worker can touch op memory afterwards.
  fn shutdown(&mut self) {
    self.shutting_down.store(true, Ordering::SeqCst);
    self.jobs = None;
    // Bounded by the workers: with the queue closed and their blocking I/O
    // cancelled, each one returns.
    while self.workers.iter().any(|w| !w.is_finished()) {
      for worker in &self.workers {
        if !worker.is_finished() {
          // SAFETY: the thread handle is alive while we hold its JoinHandle;
          // cancelling with no I/O pending is harmless.
          unsafe { CancelSynchronousIo(worker.as_raw_handle()) };
        }
      }
      thread::sleep(Duration::from_millis(1));
    }
    for worker in self.workers.drain(..) {
      let _ = worker.join();
    }
  }
}

fn worker_loop(
  port: HANDLE,
  rx: &Mutex<mpsc::Receiver<BlockingJob>>,
  shutting_down: &AtomicBool,
  #[cfg(test)] refuse_posts: &AtomicUsize,
) {
  // Runs for the pool's lifetime: it ends when `BlockingPool::shutdown`
  // closes the queue (or another worker panicked holding the lock).
  loop {
    let job = match rx.lock() {
      Ok(rx) => rx.recv(),
      Err(_) => return,
    };
    let Ok(BlockingJob { op, key }) = job else { return };
    if shutting_down.load(Ordering::SeqCst) {
      // The backend is going away; nobody will reap this. The worker goes
      // on taking jobs until the queue is empty and closed, so that no job
      // still queued is run.
      continue;
    }
    let result = run_blocking(op);
    // Only the key travels with the result: whoever reaps it reports it.
    // This box is the only copy. It stays with the worker until the port
    // accepts it.
    let mut done = Box::new(BlockingDone { result, key });
    loop {
      let raw = Box::into_raw(done);
      let queued = queue_blocking_done(
        port,
        raw,
        #[cfg(test)]
        refuse_posts,
      );
      if queued {
        break;
      }
      // SAFETY: `queue_blocking_done` did not queue the packet, so `raw`
      // still belongs to this worker.
      done = unsafe { Box::from_raw(raw) };
      // `PostQueuedCompletionStatus` fails when the kernel is briefly out
      // of room for a packet. This worker's port stays open until the
      // worker returns, so try again. Dropping `done` would never report
      // the operation and would leave `blocking_in_flight` high, so
      // `wait(None)` could block with nothing left to wake it.
      thread::sleep(Duration::from_millis(1));
    }
  }
}

/// Queues `done` on `port` under [`BLOCKING_KEY`].
///
/// Returns whether the port took `done`. On `false` the caller still owns
/// the box.
fn queue_blocking_done(
  port: HANDLE,
  done: *mut BlockingDone,
  #[cfg(test)] refuse_posts: &AtomicUsize,
) -> bool {
  // A test asks for this failure so the worker's retry can be observed.
  // The packet is not given to the port, and the caller still owns `done`.
  #[cfg(test)]
  if refuse_posts
    .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
    .is_ok()
  {
    return false;
  }
  // SAFETY: `done` is a boxed `BlockingDone` the caller owns. The port
  // becomes the owner only when this returns true; `reap` turns it back
  // into a `Box`. A false return leaves the box with the caller.
  unsafe {
    PostQueuedCompletionStatus(port, 0, BLOCKING_KEY, done.cast()) != FALSE
  }
}

/// Windows I/O completion port backend.
pub struct Iocp {
  port: HANDLE,
  /// Every overlapped operation the kernel has, as the pointer the port
  /// hands back. A packet's pointer is looked up here before it is used.
  in_flight: HashSet<usize>,
  /// The same pointers by operation, which is how `cancel` names one.
  by_key: PerOp<usize>,
  entries: Vec<OVERLAPPED_ENTRY, AllocHandle>,
  connect_ex: Option<ConnectExFn>,
  pool: Option<BlockingPool>,
  /// Jobs handed to the pool whose results have not been reaped yet.
  blocking_in_flight: usize,
  /// How many times the next blocking-job posts should fail. Tests set
  /// this so a worker has to keep the result and post it again. It stays
  /// zero outside those tests.
  #[cfg(test)]
  refuse_blocking_posts: Arc<AtomicUsize>,
  /// Whether `init` raised the process's timer resolution, which `drop`
  /// then lowers again.
  fine_timer: bool,
  alloc: AllocHandle,
}

impl Default for Iocp {
  fn default() -> Self {
    Self {
      port: ptr::null_mut(),
      in_flight: HashSet::new(),
      by_key: PerOp::default(),
      entries: Vec::new_in(AllocHandle::global()),
      connect_ex: None,
      pool: None,
      blocking_in_flight: 0,
      #[cfg(test)]
      refuse_blocking_posts: Arc::new(AtomicUsize::new(0)),
      fine_timer: false,
      alloc: AllocHandle::global(),
    }
  }
}

fn neg(code: u32) -> isize {
  -(code as isize)
}

fn last_error() -> isize {
  // SAFETY: reads the calling thread's last-error value.
  neg(unsafe { GetLastError() })
}

fn last_wsa_error() -> isize {
  // SAFETY: reads the calling thread's last Winsock error.
  -(unsafe { ws::WSAGetLastError() } as isize)
}

fn io_error(err: io::Error) -> isize {
  -(err.raw_os_error().unwrap_or(ERROR_INVALID_PARAMETER as i32) as isize)
}

fn handle_of(res: &Resource) -> HANDLE {
  res.as_raw_handle()
}

fn socket_of(res: &Resource) -> ws::SOCKET {
  res.as_raw_handle() as ws::SOCKET
}

/// Returns `Ok` when `socket` is a socket, or the Winsock error otherwise.
fn probe_socket(socket: ws::SOCKET) -> Result<i32, isize> {
  let mut ty = 0i32;
  let mut len = mem::size_of::<i32>() as i32;
  // SAFETY: `ty`/`len` are valid output storage for `SO_TYPE`.
  let rc = unsafe {
    ws::getsockopt(
      socket,
      ws::SOL_SOCKET,
      ws::SO_TYPE,
      (&mut ty as *mut i32).cast(),
      &mut len,
    )
  };
  if rc == 0 { Ok(ty) } else { Err(last_wsa_error()) }
}

fn ensure_wsa() -> io::Result<()> {
  static INIT: Once = Once::new();
  let mut result = 0;
  INIT.call_once(|| {
    // SAFETY: `WSADATA` is plain old data.
    let mut data: ws::WSADATA = unsafe { mem::zeroed() };
    // SAFETY: `data` is valid output storage for `WSAStartup`.
    result = unsafe { ws::WSAStartup(0x0202, &mut data) };
  });
  if result == 0 { Ok(()) } else { Err(io::Error::from_raw_os_error(result)) }
}

impl Iocp {
  /// Creates a new uninitialized IOCP backend.
  ///
  /// Call [`init`](IoBackend::init) before using it.
  pub fn new() -> Self {
    Self::default()
  }

  /// Wakes up a thread blocked in [`wait`](IoBackend::wait).
  pub fn notify(&self) -> io::Result<()> {
    // SAFETY: posting a packet without an `OVERLAPPED` is always valid.
    let ok = unsafe {
      PostQueuedCompletionStatus(self.port, 0, NOTIFY_KEY, ptr::null())
    };
    if ok == FALSE { Err(io::Error::last_os_error()) } else { Ok(()) }
  }

  fn associate(&self, handle: HANDLE) -> Result<(), isize> {
    // SAFETY: associating any handle with our port is sound; invalid handles
    // are rejected by the kernel.
    let port = unsafe { CreateIoCompletionPort(handle, self.port, 0, 0) };
    if !port.is_null() {
      return Ok(());
    }
    // SAFETY: reads the calling thread's last-error value.
    match unsafe { GetLastError() } {
      // Already associated (handle values are reused, so this cannot be
      // tracked on our side).
      ERROR_INVALID_PARAMETER => Ok(()),
      code => Err(neg(code)),
    }
  }

  /// Hands `state` to the kernel bookkeeping; `rc` is the result of the call
  /// that started the overlapped operation.
  ///
  /// An operation the kernel refused comes back as its error, for the
  /// caller to report.
  fn track(
    &mut self,
    state: Box<Overlapped, AllocHandle>,
    started: bool,
  ) -> Option<isize> {
    if !started {
      // SAFETY: reads the calling thread's last Winsock error.
      let code = unsafe { ws::WSAGetLastError() };
      if code != ws::WSA_IO_PENDING {
        return Some(-(code as isize));
      }
    }
    let key = state.key;
    let (raw, _alloc) = Box::into_raw_with_allocator(state);
    let ptr = raw as usize;
    self.in_flight.insert(ptr);
    self.by_key.insert(key, ptr);
    None
  }

  fn submit(&mut self, key: OpKey, op: Op) -> Option<isize> {
    match op {
      Op::Nop => Some(0),
      Op::Read { fd, iovecs, iov_count, offset, flags } => {
        self.submit_read(key, os_resource(fd), iovecs, iov_count, offset, flags)
      }
      Op::Write { fd, iovecs, iov_count, offset, flags } => self.submit_write(
        key,
        os_resource(fd),
        iovecs,
        iov_count,
        offset,
        flags,
      ),
      Op::Recv { fd, msg, flags } => {
        let fd = os_resource_ref(&fd);
        let socket = socket_of(fd);
        if let Err(code) = probe_socket(socket) {
          return Some(code);
        }
        let bufs = recv_bufs(&msg);
        self.start_recv(key, fd, bufs, recv_flags(flags), msg.from)
      }
      Op::Send { fd, msg, flags } => {
        let fd = os_resource_ref(&fd);
        let socket = socket_of(fd);
        if let Err(code) = probe_socket(socket) {
          return Some(code);
        }
        let bufs = send_bufs(&msg);
        self.start_send(key, fd, bufs, send_flags(flags), msg.to)
      }
      Op::Accept { fd, addr } => {
        self.start_accept(key, os_resource_ref(&fd), addr)
      }
      Op::Connect { fd, addr } => {
        self.start_connect(key, os_resource_ref(&fd), &addr)
      }
      Op::Socket { domain, ty, proto } => {
        Some(submit_socket(domain, ty, proto))
      }
      Op::Bind { fd, addr } => Some(submit_bind(os_resource_ref(&fd), &addr)),
      Op::Listen { fd, backlog } => {
        // SAFETY: no pointers are passed.
        let rc =
          unsafe { ws::listen(socket_of(os_resource_ref(&fd)), backlog) };
        Some(if rc == 0 { 0 } else { last_wsa_error() })
      }
      Op::Shutdown { fd, how } => {
        Some(submit_shutdown(os_resource_ref(&fd), how))
      }
      Op::Ftruncate { fd, len } => {
        self.submit_ftruncate(key, os_resource(fd), len)
      }
      Op::SetTimes { target, accessed, modified } => {
        self.submit_set_times(key, target, accessed, modified)
      }
      Op::Fsync { .. }
      | Op::OpenAt { .. }
      | Op::Stat { .. }
      | Op::ReadDir { .. }
      | Op::UnlinkAt { .. }
      | Op::RenameAt { .. }
      | Op::MkdirAt { .. }
      | Op::LinkAt { .. }
      | Op::ReadlinkAt { .. }
      | Op::GetCwd { .. }
      | Op::Spawn { .. } => self.offload(key, op),
    }
  }

  /// Validates and offloads an `Ftruncate` request.
  fn submit_ftruncate(
    &mut self,
    key: OpKey,
    fd: Resource,
    len: u64,
  ) -> Option<isize> {
    if !is_valid_file_offset(Some(len)) {
      return Some(neg(ERROR_INVALID_PARAMETER));
    }
    if let Err(code) = check_handle(handle_of(&fd)) {
      return Some(code);
    }
    self.offload(key, Op::Ftruncate { fd: OpFd::Os(fd), len })
  }

  /// Validates and offloads a `SetTimes` request.
  fn submit_set_times(
    &mut self,
    key: OpKey,
    target: SetTimesTarget,
    accessed: FileTimeUpdate,
    modified: FileTimeUpdate,
  ) -> Option<isize> {
    if !is_valid_file_time(accessed) || !is_valid_file_time(modified) {
      return Some(neg(ERROR_INVALID_PARAMETER));
    }
    if let SetTimesTarget::Fd { ref fd } = target
      && let Err(code) = check_handle(handle_of(fd))
    {
      return Some(code);
    }
    self.offload(key, Op::SetTimes { target, accessed, modified })
  }

  /// Starts a `Read`: overlapped on a socket, on the blocking pool for any
  /// other handle. Split out of `submit` so each op's routing reads alone.
  fn submit_read(
    &mut self,
    key: OpKey,
    fd: Resource,
    iovecs: NonNull<RawBufMut<'static>>,
    iov_count: usize,
    offset: Option<u64>,
    flags: ReadFlags,
  ) -> Option<isize> {
    // SAFETY: the op model keeps `iov_count` buffers alive until done.
    let bufs =
      unsafe { std::slice::from_raw_parts(iovecs.as_ptr(), iov_count) };
    if !is_valid_file_offset(offset) {
      return Some(neg(ERROR_INVALID_PARAMETER));
    }
    if !flags.is_empty() {
      return Some(neg(ERROR_NOT_SUPPORTED));
    }
    if probe_socket(socket_of(&fd)).is_ok() {
      let bufs = bufs.iter().map(|b| (b.bytes_ptr(), b.bytes_len()));
      return self.start_recv(key, &fd, bufs, 0, None);
    }
    if let Err(code) = check_handle(handle_of(&fd)) {
      return Some(code);
    }
    self.offload(
      key,
      Op::Read { fd: OpFd::Os(fd), iovecs, iov_count, offset, flags },
    )
  }

  /// Starts a `Write`: overlapped on a socket, on the blocking pool for any
  /// other handle. The mirror of `submit_read`.
  fn submit_write(
    &mut self,
    key: OpKey,
    fd: Resource,
    iovecs: NonNull<RawBuf<'static>>,
    iov_count: usize,
    offset: Option<u64>,
    flags: WriteFlags,
  ) -> Option<isize> {
    // SAFETY: the op model keeps `iov_count` buffers alive until done.
    let bufs =
      unsafe { std::slice::from_raw_parts(iovecs.as_ptr(), iov_count) };
    if !is_valid_file_offset(offset) {
      return Some(neg(ERROR_INVALID_PARAMETER));
    }
    if !flags.is_empty() {
      return Some(neg(ERROR_NOT_SUPPORTED));
    }
    if probe_socket(socket_of(&fd)).is_ok() {
      let bufs = bufs.iter().map(|b| (b.bytes_ptr(), b.bytes_len()));
      return self.start_send(key, &fd, bufs, 0, None);
    }
    if let Err(code) = check_handle(handle_of(&fd)) {
      return Some(code);
    }
    self.offload(
      key,
      Op::Write { fd: OpFd::Os(fd), iovecs, iov_count, offset, flags },
    )
  }

  /// Hands an operation to the blocking pool; its result arrives through the
  /// port.
  fn offload(&mut self, key: OpKey, op: Op) -> Option<isize> {
    if self.pool.is_none() {
      match BlockingPool::new(
        self.port,
        #[cfg(test)]
        Arc::clone(&self.refuse_blocking_posts),
      ) {
        Ok(pool) => self.pool = Some(pool),
        Err(err) => return Some(io_error(err)),
      }
    }
    let Some(jobs) = self.pool.as_ref().and_then(|pool| pool.jobs.as_ref())
    else {
      return Some(neg(ERROR_NOT_SUPPORTED));
    };
    if jobs.send(BlockingJob { op, key }).is_err() {
      // Nobody will run it: the caller reports it.
      return Some(neg(ERROR_NOT_SUPPORTED));
    }
    self.blocking_in_flight += 1;
    None
  }

  fn start_recv(
    &mut self,
    key: OpKey,
    fd: &Resource,
    bufs: impl Iterator<Item = (*mut u8, usize)>,
    flags: u32,
    from: Option<NonNull<SocketAddrBuf>>,
  ) -> Option<isize> {
    let socket = socket_of(fd);
    if let Err(code) = self.associate(socket as HANDLE) {
      return Some(code);
    }
    let kind = match from {
      Some(out) => AsyncKind::RecvFrom { out },
      None => AsyncKind::Transfer,
    };
    let mut state = Overlapped::new_in(key, fd, kind, self.alloc.clone());
    state.bufs = WsaBufs::from_iter_in(bufs, self.alloc.clone());
    state.recv_flags = Some(flags);
    let rc = Self::issue_recv(&mut state);
    self.track(state, rc == 0)
  }

  /// Starts the receive `state` describes, for the first time or again.
  fn issue_recv(state: &mut Overlapped) -> i32 {
    // A finished attempt leaves its status, flags and address length here.
    // SAFETY: `OVERLAPPED` is plain old data; all-zero is its initial state.
    state.ov = unsafe { mem::zeroed() };
    state.flags = state.recv_flags.unwrap_or(0);
    state.addr_len = mem::size_of::<Storage>() as i32;
    let from = matches!(state.kind, AsyncKind::RecvFrom { .. });
    // SAFETY: every pointer refers to `state`, which stays alive (boxed and
    // tracked) until the kernel reports completion.
    unsafe {
      if from {
        ws::WSARecvFrom(
          state.socket,
          state.bufs.as_ptr(),
          state.bufs.len() as u32,
          ptr::null_mut(),
          &mut state.flags,
          (&mut state.addr as *mut Storage).cast(),
          &mut state.addr_len,
          &mut state.ov,
          None,
        )
      } else {
        ws::WSARecv(
          state.socket,
          state.bufs.as_ptr(),
          state.bufs.len() as u32,
          ptr::null_mut(),
          &mut state.flags,
          &mut state.ov,
          None,
        )
      }
    }
  }

  fn start_send(
    &mut self,
    key: OpKey,
    fd: &Resource,
    bufs: impl Iterator<Item = (*mut u8, usize)>,
    flags: u32,
    to: Option<std::net::SocketAddr>,
  ) -> Option<isize> {
    let socket = socket_of(fd);
    if let Err(code) = self.associate(socket as HANDLE) {
      return Some(code);
    }
    let mut state =
      Overlapped::new_in(key, fd, AsyncKind::Transfer, self.alloc.clone());
    state.bufs = WsaBufs::from_iter_in(bufs, self.alloc.clone());
    if let Some(to) = to {
      let (addr, len) = socket_addr_to_storage(to);
      state.addr = addr;
      state.addr_len = len;
    }
    let state_ptr: *mut Overlapped = &mut *state;
    // SAFETY: as in `issue_recv`.
    let rc = unsafe {
      let state = &mut *state_ptr;
      if to.is_some() {
        ws::WSASendTo(
          socket,
          state.bufs.as_ptr(),
          state.bufs.len() as u32,
          ptr::null_mut(),
          flags,
          (&state.addr as *const Storage).cast(),
          state.addr_len,
          &mut state.ov,
          None,
        )
      } else {
        ws::WSASend(
          socket,
          state.bufs.as_ptr(),
          state.bufs.len() as u32,
          ptr::null_mut(),
          flags,
          &mut state.ov,
          None,
        )
      }
    };
    self.track(state, rc == 0)
  }

  fn start_accept(
    &mut self,
    key: OpKey,
    fd: &Resource,
    out: NonNull<SocketAddrBuf>,
  ) -> Option<isize> {
    let listener = socket_of(fd);
    if let Err(code) = probe_socket(listener) {
      return Some(code);
    }
    let family = match local_addr(listener) {
      Ok((storage, _)) => storage.ss_family as i32,
      Err(code) => return Some(code),
    };
    // SAFETY: plain socket creation; no pointers are passed.
    let accepted = unsafe {
      ws::WSASocketW(
        family,
        ws::SOCK_STREAM,
        0,
        ptr::null(),
        0,
        ws::WSA_FLAG_OVERLAPPED | ws::WSA_FLAG_NO_HANDLE_INHERIT,
      )
    };
    if accepted == ws::INVALID_SOCKET {
      return Some(last_wsa_error());
    }
    let mut state = Overlapped::new_in(
      key,
      fd,
      AsyncKind::Accept { accepted, out, buf: [0; 2 * ACCEPT_ADDR_LEN] },
      self.alloc.clone(),
    );
    if let Err(code) = self.associate(listener as HANDLE) {
      // Not started: the caller reports it.
      return Some(code);
    }
    let state_ptr: *mut Overlapped = &mut *state;
    let mut received = 0u32;
    // SAFETY: the output buffer and `OVERLAPPED` live in `state`, which stays
    // alive until completion.
    let ok = unsafe {
      let state = &mut *state_ptr;
      let AsyncKind::Accept { buf, .. } = &mut state.kind else {
        unreachable!()
      };
      ws::AcceptEx(
        listener,
        accepted,
        buf.as_mut_ptr().cast(),
        0,
        ACCEPT_ADDR_LEN as u32,
        ACCEPT_ADDR_LEN as u32,
        &mut received,
        &mut state.ov,
      )
    };
    self.track(state, ok != FALSE)
  }

  fn start_connect(
    &mut self,
    key: OpKey,
    fd: &Resource,
    addr: &SocketAddrBuf,
  ) -> Option<isize> {
    let socket = socket_of(fd);
    let sock_type = match probe_socket(socket) {
      Ok(ty) => ty,
      Err(code) => return Some(code),
    };
    let (storage, len) = match socket_addr_buf_to_storage(addr) {
      Ok(lowered) => lowered,
      Err(err) => return Some(io_error(err)),
    };

    // ConnectEx only supports connection-oriented IP sockets; Unix-domain and
    // datagram connects are local and complete synchronously.
    if addr.family == SocketAddrFamily::Unix || sock_type == ws::SOCK_DGRAM {
      // SAFETY: `storage` holds a valid address of `len` bytes.
      let rc = unsafe {
        ws::connect(socket, (&storage as *const Storage).cast(), len)
      };
      return Some(if rc == 0 { 0 } else { last_wsa_error() });
    }

    if let Err(code) = ensure_bound(socket, storage.ss_family) {
      return Some(code);
    }
    let connect_ex = match self.connect_ex(socket) {
      Ok(connect_ex) => connect_ex,
      Err(code) => return Some(code),
    };
    if let Err(code) = self.associate(socket as HANDLE) {
      return Some(code);
    }
    let mut state =
      Overlapped::new_in(key, fd, AsyncKind::Connect, self.alloc.clone());
    state.addr = storage;
    state.addr_len = len;
    let state_ptr: *mut Overlapped = &mut *state;
    // SAFETY: the address and `OVERLAPPED` live in `state` until completion.
    let ok = unsafe {
      let state = &mut *state_ptr;
      connect_ex(
        socket,
        (&state.addr as *const Storage).cast(),
        state.addr_len,
        ptr::null(),
        0,
        ptr::null_mut(),
        &mut state.ov,
      )
    };
    self.track(state, ok != FALSE)
  }

  fn connect_ex(&mut self, socket: ws::SOCKET) -> Result<ConnectExFn, isize> {
    if let Some(connect_ex) = self.connect_ex {
      return Ok(connect_ex);
    }
    let guid = ws::WSAID_CONNECTEX;
    let mut func: ws::LPFN_CONNECTEX = None;
    let mut bytes = 0u32;
    // SAFETY: in/out buffers are valid for the sizes passed.
    let rc = unsafe {
      ws::WSAIoctl(
        socket,
        ws::SIO_GET_EXTENSION_FUNCTION_POINTER,
        (&guid as *const windows_sys::core::GUID).cast(),
        mem::size_of_val(&guid) as u32,
        (&mut func as *mut ws::LPFN_CONNECTEX).cast(),
        mem::size_of::<ws::LPFN_CONNECTEX>() as u32,
        &mut bytes,
        ptr::null_mut(),
        None,
      )
    };
    if rc != 0 {
      return Err(last_wsa_error());
    }
    let func = func.ok_or(neg(ERROR_NOT_SUPPORTED))?;
    self.connect_ex = Some(func);
    Ok(func)
  }

  /// Turns a completed overlapped operation into its raw result.
  fn finish(&mut self, mut state: Box<Overlapped, AllocHandle>) -> isize {
    let mut bytes = 0u32;
    let mut flags = 0u32;
    // SAFETY: the operation has completed, so querying its result does not
    // block and `state.ov` is no longer written by the kernel.
    let ok = unsafe {
      ws::WSAGetOverlappedResult(
        state.socket,
        &state.ov,
        &mut bytes,
        FALSE,
        &mut flags,
      )
    };
    if ok == FALSE {
      // SAFETY: reads the calling thread's last Winsock error.
      let code = unsafe { ws::WSAGetLastError() };
      // A datagram larger than the buffer is truncated, as on Unix, rather
      // than failing the receive.
      let truncated = code == ws::WSAEMSGSIZE
        && matches!(
          state.kind,
          AsyncKind::Transfer | AsyncKind::RecvFrom { .. }
        );
      if !truncated {
        return -(code as isize);
      }
    }

    match &mut state.kind {
      AsyncKind::Transfer => bytes as isize,
      AsyncKind::RecvFrom { out } => {
        if let Ok(addr) =
          socket_addr_buf_from_storage(&state.addr, state.addr_len)
        {
          // SAFETY: `out` is op-owned output storage.
          unsafe { out.as_ptr().write(addr) };
        }
        bytes as isize
      }
      AsyncKind::Accept { accepted, out, .. } => {
        Self::finish_accept(state.socket, accepted, *out)
      }
      AsyncKind::Connect => Self::finish_connect(state.socket),
    }
  }

  /// Completes an `AcceptEx` on `listener`: gives the accepted socket its
  /// listener's context, reports the peer address, and hands the socket out
  /// (so dropping the state no longer closes it). Split out of `finish`.
  fn finish_accept(
    listener: ws::SOCKET,
    accepted: &mut ws::SOCKET,
    out: NonNull<SocketAddrBuf>,
  ) -> isize {
    // `finish` runs once per operation, and only it hands the socket out.
    assert_ne!(*accepted, ws::INVALID_SOCKET, "accepted socket handed out");
    // SAFETY: `listener` is a valid `SOCKET` value to copy from.
    let rc = unsafe {
      ws::setsockopt(
        *accepted,
        ws::SOL_SOCKET,
        ws::SO_UPDATE_ACCEPT_CONTEXT,
        (&listener as *const ws::SOCKET).cast(),
        mem::size_of::<ws::SOCKET>() as i32,
      )
    };
    if rc != 0 {
      return last_wsa_error();
    }
    if let Ok((storage, len)) = peer_addr(*accepted)
      && let Ok(addr) = socket_addr_buf_from_storage(&storage, len)
    {
      // SAFETY: `out` is op-owned output storage.
      unsafe { out.as_ptr().write(addr) };
    }
    mem::replace(accepted, ws::INVALID_SOCKET) as isize
  }

  /// Completes a `ConnectEx` on `socket` by giving it its connected context,
  /// which `getpeername` and `shutdown` need. Split out of `finish`.
  fn finish_connect(socket: ws::SOCKET) -> isize {
    // SAFETY: no option value is passed.
    let rc = unsafe {
      ws::setsockopt(
        socket,
        ws::SOL_SOCKET,
        ws::SO_UPDATE_CONNECT_CONTEXT,
        ptr::null(),
        0,
      )
    };
    if rc != 0 { last_wsa_error() } else { 0 }
  }

  /// Dequeues completion packets, waiting up to `timeout` ms for the first.
  ///
  /// Returns `false` when the wait timed out without any packet (including
  /// wake-ups from [`Iocp::notify`]).
  ///
  /// `done` is `None` when the backend is being dropped: nobody is left to
  /// report to.
  fn reap(
    &mut self,
    timeout: u32,
    mut done: Option<&mut Done<'_>>,
  ) -> io::Result<bool> {
    let mut removed = 0u32;
    // SAFETY: `entries` has room for `ENTRIES_MAX` entries.
    let ok = unsafe {
      GetQueuedCompletionStatusEx(
        self.port,
        self.entries.as_mut_ptr(),
        ENTRIES_MAX as u32,
        &mut removed,
        timeout,
        FALSE,
      )
    };
    if ok == FALSE {
      // SAFETY: reads the calling thread's last-error value.
      return match unsafe { GetLastError() } {
        WAIT_TIMEOUT => Ok(false),
        code => Err(io::Error::from_raw_os_error(code as i32)),
      };
    }
    // The kernel fills at most the `ENTRIES_MAX` entries it was given, which
    // bounds the loop below.
    assert!(removed as usize <= ENTRIES_MAX, "more entries than asked for");
    // SAFETY: the kernel initialized the first `removed` entries.
    unsafe { self.entries.set_len(removed as usize) };
    let mut entries =
      mem::replace(&mut self.entries, Vec::new_in(self.alloc.clone()));
    for entry in &entries {
      if entry.lpCompletionKey == BLOCKING_KEY {
        // SAFETY: workers post `Box<BlockingDone>` pointers under this key.
        let posted =
          unsafe { Box::from_raw(entry.lpOverlapped.cast::<BlockingDone>()) };
        self.reap_blocking(*posted, done.as_deref_mut());
        continue;
      }
      if entry.lpCompletionKey == NOTIFY_KEY || entry.lpOverlapped.is_null() {
        continue;
      }
      let ptr = entry.lpOverlapped as *mut Overlapped;
      if !self.in_flight.remove(&(ptr as usize)) {
        continue;
      }
      // SAFETY: `ptr` came from `Box::into_raw_with_allocator` on
      // `Box<Overlapped, AllocHandle>` in `track` and the kernel is done with
      // it.
      let state = unsafe { Box::from_raw_in(ptr, self.alloc.clone()) };
      self.reap_overlapped(state, done.as_deref_mut());
    }
    entries.clear();
    self.entries = entries;
    Ok(true)
  }

  /// Reports a result a pool worker posted. Split out of `reap`.
  #[inline]
  fn reap_blocking(
    &mut self,
    posted: BlockingDone,
    done: Option<&mut Done<'_>>,
  ) {
    // Every posted result is for a job `offload` counted.
    assert!(self.blocking_in_flight > 0, "blocking result without a job");
    self.blocking_in_flight -= 1;
    let BlockingDone { result, key } = posted;
    if let Some(done) = done {
      // SAFETY: the worker finished the job before it posted this, so
      // nothing uses the operation's addresses. The result is the job's.
      unsafe { done.complete(key, result) };
    }
  }

  /// Reports an overlapped operation the kernel finished with, or starts a
  /// receive again that another one's cancellation aborted. `state` is no
  /// longer in `in_flight`. Split out of `reap`.
  #[inline]
  fn reap_overlapped(
    &mut self,
    mut state: Box<Overlapped, AllocHandle>,
    done: Option<&mut Done<'_>>,
  ) {
    let key = state.key;
    self.by_key.take(key);
    if state.aborted_with_another() {
      let rc = Self::issue_recv(&mut state);
      // Back in flight, unless it could not be started again.
      if let Some(result) = self.track(state, rc == 0)
        && let Some(done) = done
      {
        // SAFETY: the kernel refused to start the operation again, so it
        // has none of its addresses. An error claims nothing.
        unsafe { done.complete(key, result) };
      }
      return;
    }
    let asked_to_stop = state.cancelled;
    let result = self.finish(state);
    let Some(done) = done else {
      return;
    };
    // SAFETY: this is the operation's own completion packet, so the
    // kernel is done with its memory, and the result is the kernel's.
    unsafe {
      if asked_to_stop && result == neg(ERROR_OPERATION_ABORTED) {
        done.cancelled(key, result)
      } else {
        done.complete(key, result)
      }
    }
  }
}

impl Drop for Iocp {
  fn drop(&mut self) {
    if self.fine_timer {
      // SAFETY: pairs the `timeBeginPeriod(1)` that `init` made.
      unsafe { timeEndPeriod(1) };
    }
    if self.port.is_null() {
      return;
    }
    self.drain_in_flight();
    // SAFETY: the port is owned by this backend.
    unsafe { CloseHandle(self.port) };
  }
}

impl Iocp {
  /// Stops the worker pool, cancels every overlapped operation and waits,
  /// for at most `DRAIN_GRACE`, for their packets. Anything left after that
  /// is leaked rather than freed while possibly in use.
  ///
  /// The driver has asked for this already, through `cancel` and `wait`,
  /// before it drops a backend. This is for a backend dropped on its own.
  fn drain_in_flight(&mut self) {
    if self.port.is_null() {
      return;
    }
    // Workers write into op memory; stop them first.
    if let Some(mut pool) = self.pool.take() {
      pool.shutdown();
    }
    for &ptr in &self.in_flight {
      let state = ptr as *mut Overlapped;
      // SAFETY: `state` is a live in-flight operation. The kernel only
      // writes its `ov`.
      unsafe {
        (*state).cancelled = true;
        CancelIoEx((*state).socket as HANDLE, &(*state).ov);
      }
    }
    // Cancelled operations still post a packet; drain them so the kernel is
    // done with their memory before it is freed.
    let deadline = Instant::now() + DRAIN_GRACE;
    // Bounded by `deadline`: each pass waits at most the time left.
    while !self.in_flight.is_empty() {
      let remaining = deadline.saturating_duration_since(Instant::now());
      if remaining.is_zero() {
        break;
      }
      let ms = remaining.as_millis().clamp(1, 100) as u32;
      if self.reap(ms, None).is_err() {
        break;
      }
    }
    // Free results the workers posted that were never reaped. Bounded by
    // the packets queued: the workers have stopped, and each pass dequeues
    // at least one.
    while self.reap(0, None).unwrap_or(false) {}
    if !self.in_flight.is_empty() {
      mem::forget(self.alloc.clone());
    }
  }
}

impl IoBackend for Iocp {
  fn init(&mut self, cap: usize) -> io::Result<()> {
    self.init_in(cap, AllocHandle::global())
  }

  fn init_in(&mut self, cap: usize, alloc: AllocHandle) -> io::Result<()> {
    let oom = |_| io::Error::from(io::ErrorKind::OutOfMemory);
    let by_key = PerOp::try_new_in(cap, alloc.clone()).map_err(oom)?;
    let entries =
      try_vec_with_capacity_in(ENTRIES_MAX, alloc.clone()).map_err(oom)?;
    ensure_wsa()?;
    // SAFETY: creating a fresh completion port.
    let port = unsafe {
      CreateIoCompletionPort(INVALID_HANDLE_VALUE, ptr::null_mut(), 0, 1)
    };
    if port.is_null() {
      return Err(io::Error::last_os_error());
    }
    if let Some(mut pool) = self.pool.take() {
      pool.shutdown();
    }
    self.blocking_in_flight = 0;
    if !self.port.is_null() {
      // SAFETY: the previous port is owned by this backend.
      unsafe { CloseHandle(self.port) };
    }
    self.port = port;
    // A timed wait on the port ends on a timer tick, 15.6 ms apart by
    // default, so a timer could fire up to that late. 1 ms ticks bound it
    // as epoll and kqueue do. Without them waits are only coarser.
    // SAFETY: takes no pointers; `drop` makes the matching end call.
    if !self.fine_timer && unsafe { timeBeginPeriod(1) } == TIMERR_NOERROR {
      self.fine_timer = true;
    }
    self.in_flight = HashSet::with_capacity(cap);
    self.by_key = by_key;
    self.entries = entries;
    self.alloc = alloc;
    Ok(())
  }

  fn start(
    &mut self,
    queued: Queued<'_>,
    _step_arena: &mut Arena,
    done: &mut Done<'_>,
  ) -> Started {
    if queued.as_op().has_direct_fd() {
      return queued.refuse(neg(ERROR_NOT_SUPPORTED));
    }
    let (started, key, op) = queued.begin();
    // Every path keeps it: in an `Overlapped`, in a job, or for one call.
    let op = mem::replace(op, Op::Nop);
    if let Some(result) = self.submit(key, op) {
      // SAFETY: the operation was performed on this thread or refused, so
      // neither the kernel nor a worker has its addresses. The result is
      // that call's own.
      unsafe { done.complete(key, result) };
    }
    started
  }

  fn cancel(&mut self, key: OpKey, _done: &mut Done<'_>) {
    // A job on the blocking pool is not found here; it runs to completion.
    let Some(&ptr) = self.by_key.get(key) else {
      return;
    };
    let state = ptr as *mut Overlapped;
    // The operation stays in flight: the kernel reports it, aborted or
    // finished, through the port like any other completion.
    // SAFETY: `by_key` holds a pointer for as long as `in_flight` does, and
    // every pointer in `in_flight` is a live boxed `Overlapped`. The kernel
    // only writes its `ov`.
    unsafe {
      (*state).cancelled = true;
      CancelIoEx((*state).socket as HANDLE, &(*state).ov);
    }
  }

  fn wait(
    &mut self,
    timeout: Option<Duration>,
    done: &mut Done<'_>,
  ) -> io::Result<()> {
    // Something is ready already: take what the port has without blocking.
    if done.waiting() > 0 {
      if !self.in_flight.is_empty() || self.blocking_in_flight != 0 {
        self.reap(0, Some(done))?;
      }
      return Ok(());
    }
    let Some(timeout) = timeout else {
      self.reap(u32::MAX, Some(done))?;
      return Ok(());
    };

    // Windows waits are tick-based and may return before the timeout. Keep
    // waiting for the remainder so callers never wake before their deadline,
    // as with epoll/kqueue.
    let deadline = Instant::now() + timeout;
    // Bounded by `deadline`: each pass waits for the time left, and the
    // last one, with none left, returns.
    loop {
      let remaining = deadline.saturating_duration_since(Instant::now());
      let ms =
        remaining.as_nanos().div_ceil(1_000_000).min(u32::MAX as u128 - 1);
      if self.reap(ms as u32, Some(&mut *done))? || remaining.is_zero() {
        return Ok(());
      }
    }
  }

  fn resource_close(&self) -> crate::api::resource::ResourceClose {
    crate::api::resource::ResourceClose::native()
  }
}

/// Runs an operation that has no overlapped form on a pool worker.
fn run_blocking(op: Op) -> isize {
  blocking_result(op).unwrap_or(neg(ERROR_NOT_SUPPORTED))
}

/// Runs an operation on a pool worker and returns its raw result, or `None`
/// when it has no blocking form. Operations on paths are in
/// `blocking_path_result`.
fn os_resource(fd: OpFd) -> Resource {
  let Some(res) = fd.into_os() else {
    unreachable!("direct descriptors are rejected in start");
  };
  res
}

fn os_resource_ref(fd: &OpFd) -> &Resource {
  let Some(res) = fd.as_os() else {
    unreachable!("direct descriptors are rejected in start");
  };
  res
}

fn blocking_result(op: Op) -> Option<isize> {
  match op {
    Op::Read { fd, iovecs, iov_count, offset, .. } => {
      // SAFETY: the op model keeps `iov_count` buffers alive until done.
      let bufs =
        unsafe { std::slice::from_raw_parts(iovecs.as_ptr(), iov_count) };
      Some(file_transfer(handle_of(os_resource_ref(&fd)), bufs, offset, false))
    }
    Op::Write { fd, iovecs, iov_count, offset, .. } => {
      // SAFETY: the op model keeps `iov_count` buffers alive until done.
      let bufs =
        unsafe { std::slice::from_raw_parts(iovecs.as_ptr(), iov_count) };
      Some(file_transfer(handle_of(os_resource_ref(&fd)), bufs, offset, true))
    }
    Op::Fsync { fd, data_only: _ } => {
      // SAFETY: no pointers are passed.
      let ok = unsafe { FlushFileBuffers(handle_of(os_resource_ref(&fd))) };
      Some(if ok == FALSE { last_error() } else { 0 })
    }
    Op::Ftruncate { fd, len } => {
      Some(ftruncate(handle_of(os_resource_ref(&fd)), len))
    }
    Op::SetTimes { target, accessed, modified } => {
      Some(set_times(&target, accessed, modified).map_or_else(io_error, |()| 0))
    }
    Op::OpenAt { dir_fd, path, flags, mode: _ } => {
      Some(open_at(&dir_fd, &path, flags).unwrap_or_else(io_error))
    }
    Op::Stat { target, out } => Some(match stat(&target) {
      Ok(stat) => {
        // SAFETY: `out` is op-owned output storage valid until completion.
        unsafe { out.as_ptr().write(stat) };
        0
      }
      Err(err) => io_error(err),
    }),
    Op::ReadDir {
      fd,
      raw_buf,
      raw_cap,
      entries,
      entries_cap,
      opaque,
      opaque_drop,
      out,
    } => {
      // SAFETY: all pointers are op-owned storage valid until completion.
      let result = unsafe {
        read_dir(
          &fd,
          std::slice::from_raw_parts_mut(raw_buf.as_ptr(), raw_cap),
          std::slice::from_raw_parts_mut(entries.as_ptr(), entries_cap),
          &mut *opaque.as_ptr(),
          &mut *opaque_drop.as_ptr(),
        )
      };
      Some(match result {
        Ok(result) => {
          // SAFETY: `out` is op-owned output storage.
          unsafe { out.as_ptr().write(result) };
          0
        }
        Err(err) => io_error(err),
      })
    }
    op => blocking_path_result(op),
  }
}

/// Truncates or extends `handle` to `len` bytes.
fn ftruncate(handle: HANDLE, len: u64) -> isize {
  let Ok(end) = i64::try_from(len) else {
    return neg(ERROR_INVALID_PARAMETER);
  };
  let info = FILE_END_OF_FILE_INFO { EndOfFile: end };
  // SAFETY: `info` is valid for `size_of::<FILE_END_OF_FILE_INFO>()` bytes.
  let ok = unsafe {
    SetFileInformationByHandle(
      handle,
      FileEndOfFileInfo,
      (&raw const info).cast(),
      mem::size_of::<FILE_END_OF_FILE_INFO>() as u32,
    )
  };
  if ok == FALSE { last_error() } else { 0 }
}

/// Runs a path, link, working-directory or spawn operation for
/// `blocking_result`, which keeps the operations on open handles. `None`
/// for an operation that has no blocking form.
fn blocking_path_result(op: Op) -> Option<isize> {
  match op {
    Op::UnlinkAt { dir_fd, path, kind } => Some(
      resolve(&dir_fd, &path)
        .and_then(|path| match kind {
          UnlinkKind::File => fs::remove_file(path),
          UnlinkKind::Directory => fs::remove_dir(path),
        })
        .map_or_else(io_error, |()| 0),
    ),
    Op::RenameAt { old_dir_fd, old_path, new_dir_fd, new_path } => Some(
      resolve(&old_dir_fd, &old_path)
        .and_then(|old| fs::rename(old, resolve(&new_dir_fd, &new_path)?))
        .map_or_else(io_error, |()| 0),
    ),
    Op::MkdirAt { dir_fd, path, mode: _ } => Some(
      resolve(&dir_fd, &path)
        .and_then(fs::create_dir)
        .map_or_else(io_error, |()| 0),
    ),
    Op::LinkAt { kind, source_dir_fd, source_path, new_dir_fd, new_path } => {
      Some(
        link_at(kind, &source_dir_fd, &source_path, &new_dir_fd, &new_path)
          .map_or_else(io_error, |()| 0),
      )
    }
    Op::ReadlinkAt { dir_fd, path, buf, buf_len } => {
      Some(resolve(&dir_fd, &path).and_then(fs::read_link).map_or_else(
        io_error,
        |target| {
          let bytes = target.as_os_str().as_encoded_bytes();
          let len = bytes.len().min(buf_len);
          // SAFETY: `buf` is op-owned output storage of `buf_len` bytes.
          unsafe {
            ptr::copy_nonoverlapping(bytes.as_ptr(), buf.as_ptr(), len)
          };
          len as isize
        },
      ))
    }
    Op::GetCwd { out } => Some(match std::env::current_dir() {
      Ok(cwd) => {
        // SAFETY: `out` is op-owned output storage.
        unsafe { out.as_ptr().write(cwd.into_os_string()) };
        0
      }
      Err(err) => io_error(err),
    }),
    Op::Spawn { spec } => Some(spawn(&spec).unwrap_or_else(io_error)),
    _ => None,
  }
}

/// Creates an overlapped, non-inheritable socket for `Op::Socket`. Split out
/// of `Iocp::submit`; it completes at once, so it returns the raw result.
fn submit_socket(domain: SockDomain, ty: SockType, proto: SockProto) -> isize {
  match socket_to_raw(domain, ty, proto) {
    Ok((domain, ty, proto)) => {
      // SAFETY: plain socket creation; no pointers are passed.
      let socket = unsafe {
        ws::WSASocketW(
          domain,
          ty,
          proto,
          ptr::null(),
          0,
          ws::WSA_FLAG_OVERLAPPED | ws::WSA_FLAG_NO_HANDLE_INHERIT,
        )
      };
      if socket == ws::INVALID_SOCKET {
        last_wsa_error()
      } else {
        socket as isize
      }
    }
    Err(code) => -(code as isize),
  }
}

/// Binds `fd` to `addr` for `Op::Bind`. Split out of `Iocp::submit`; it
/// completes at once, so it returns the raw result.
fn submit_bind(fd: &Resource, addr: &SocketAddrBuf) -> isize {
  match socket_addr_buf_to_storage(addr) {
    Ok((storage, len)) => {
      // SAFETY: `storage` holds a valid address of `len` bytes.
      let rc = unsafe {
        ws::bind(socket_of(fd), (&storage as *const Storage).cast(), len)
      };
      if rc == 0 { 0 } else { last_wsa_error() }
    }
    Err(err) => io_error(err),
  }
}

fn submit_shutdown(fd: &Resource, how: ShutdownHow) -> isize {
  let how = match how {
    ShutdownHow::Read => ws::SD_RECEIVE,
    ShutdownHow::Write => ws::SD_SEND,
    ShutdownHow::Both => ws::SD_BOTH,
  };
  // SAFETY: no pointers are passed.
  let rc = unsafe { ws::shutdown(socket_of(fd), how) };
  if rc == 0 { 0 } else { last_wsa_error() }
}

/// Fails fast on handles that are not open, as the readiness backends do,
/// instead of handing them to a worker.
fn check_handle(handle: HANDLE) -> Result<(), isize> {
  // SAFETY: `GetFileType` accepts any handle value.
  if unsafe { GetFileType(handle) } == FILE_TYPE_UNKNOWN {
    // SAFETY: reads the calling thread's last-error value.
    let code = unsafe { GetLastError() };
    if code != NO_ERROR {
      return Err(neg(code));
    }
  }
  Ok(())
}

/// Translates [`RecvFlags`] to `WSARecv` flags.
fn recv_flags(flags: RecvFlags) -> u32 {
  let mut bits = 0;
  for (flag, native) in
    [(RecvFlags::PEEK, ws::MSG_PEEK), (RecvFlags::OOB, ws::MSG_OOB)]
  {
    if flags.contains(flag) {
      bits |= native;
    }
  }
  bits as u32
}

/// Translates [`SendFlags`] to `WSASend` flags.
fn send_flags(flags: SendFlags) -> u32 {
  let mut bits = 0;
  for (flag, native) in
    [(SendFlags::OOB, ws::MSG_OOB), (SendFlags::DONTROUTE, ws::MSG_DONTROUTE)]
  {
    if flags.contains(flag) {
      bits |= native;
    }
  }
  bits as u32
}

fn recv_bufs(msg: &MsgRecv) -> impl Iterator<Item = (*mut u8, usize)> + '_ {
  // SAFETY: the op model keeps `buf_count` descriptors alive until done.
  let bufs = unsafe {
    std::slice::from_raw_parts(msg.bufs.as_ptr(), msg.buf_count.get())
  };
  bufs.iter().map(|b| (b.ptr.as_ptr(), b.len))
}

fn send_bufs(msg: &MsgSend) -> impl Iterator<Item = (*mut u8, usize)> + '_ {
  // SAFETY: the op model keeps `buf_count` descriptors alive until done.
  let bufs = unsafe {
    std::slice::from_raw_parts(msg.bufs.as_ptr(), msg.buf_count.get())
  };
  bufs.iter().map(|b| (b.ptr.as_ptr(), b.len))
}

fn local_addr(socket: ws::SOCKET) -> Result<(Storage, SockLen), isize> {
  // SAFETY: plain old data.
  let mut storage: Storage = unsafe { mem::zeroed() };
  let mut len = mem::size_of::<Storage>() as i32;
  // SAFETY: `storage`/`len` are valid output storage.
  let rc = unsafe {
    ws::getsockname(socket, (&mut storage as *mut Storage).cast(), &mut len)
  };
  if rc == 0 { Ok((storage, len)) } else { Err(last_wsa_error()) }
}

fn peer_addr(socket: ws::SOCKET) -> Result<(Storage, SockLen), isize> {
  // SAFETY: plain old data.
  let mut storage: Storage = unsafe { mem::zeroed() };
  let mut len = mem::size_of::<Storage>() as i32;
  // SAFETY: `storage`/`len` are valid output storage.
  let rc = unsafe {
    ws::getpeername(socket, (&mut storage as *mut Storage).cast(), &mut len)
  };
  if rc == 0 { Ok((storage, len)) } else { Err(last_wsa_error()) }
}

/// `ConnectEx` requires a bound socket; bind to the wildcard address if the
/// caller has not bound it yet.
fn ensure_bound(socket: ws::SOCKET, family: u16) -> Result<(), isize> {
  match local_addr(socket) {
    Ok(_) => return Ok(()),
    Err(code) if code == -(ws::WSAEINVAL as isize) => {}
    Err(code) => return Err(code),
  }
  let wildcard: std::net::SocketAddr = if family == ws::AF_INET6 {
    (std::net::Ipv6Addr::UNSPECIFIED, 0).into()
  } else {
    (std::net::Ipv4Addr::UNSPECIFIED, 0).into()
  };
  let (storage, len) = socket_addr_to_storage(wildcard);
  // SAFETY: `storage` holds a valid address of `len` bytes.
  let rc =
    unsafe { ws::bind(socket, (&storage as *const Storage).cast(), len) };
  if rc == 0 { Ok(()) } else { Err(last_wsa_error()) }
}

/// Synchronous read/write on a non-socket handle.
fn file_transfer<B: crate::backend::op::ByteSpan>(
  handle: HANDLE,
  bufs: &[B],
  offset: Option<u64>,
  write: bool,
) -> isize {
  let mut total = 0usize;
  for buf in bufs {
    let at = offset.map(|offset| offset + total as u64);
    let len = buf.bytes_len().min(u32::MAX as usize) as u32;
    match transfer_once(handle, buf.bytes_ptr(), len, at, write) {
      Ok(n) => {
        total += n as usize;
        if n < len {
          break;
        }
      }
      Err(code) if total == 0 => return code,
      Err(_) => break,
    }
  }
  total as isize
}

fn transfer_once(
  handle: HANDLE,
  ptr: *mut u8,
  len: u32,
  at: Option<u64>,
  write: bool,
) -> Result<u32, isize> {
  // SAFETY: plain old data.
  let mut ov: OVERLAPPED = unsafe { mem::zeroed() };
  let ov_ptr = match at {
    Some(at) => {
      ov.Anonymous.Anonymous.Offset = at as u32;
      ov.Anonymous.Anonymous.OffsetHigh = (at >> 32) as u32;
      &mut ov as *mut OVERLAPPED
    }
    None => ptr::null_mut(),
  };
  let mut n = 0u32;
  // SAFETY: `ptr` is valid for `len` bytes for the op lifetime; `ov` outlives
  // the call (and the wait below for handles opened for overlapped I/O).
  let ok = unsafe {
    if write {
      WriteFile(handle, ptr, len, &mut n, ov_ptr)
    } else {
      ReadFile(handle, ptr, len, &mut n, ov_ptr)
    }
  };
  if ok != FALSE {
    return Ok(n);
  }
  // SAFETY: reads the calling thread's last-error value.
  match unsafe { GetLastError() } {
    ERROR_IO_PENDING if !ov_ptr.is_null() => {
      // SAFETY: waits for the operation started above on `ov`.
      let ok = unsafe { GetOverlappedResult(handle, ov_ptr, &mut n, TRUE) };
      if ok != FALSE {
        Ok(n)
      } else {
        // SAFETY: reads the calling thread's last-error value.
        match unsafe { GetLastError() } {
          ERROR_HANDLE_EOF | ERROR_BROKEN_PIPE if !write => Ok(0),
          code => Err(neg(code)),
        }
      }
    }
    ERROR_HANDLE_EOF | ERROR_BROKEN_PIPE if !write => Ok(0),
    code => Err(neg(code)),
  }
}

fn final_path(handle: HANDLE) -> io::Result<PathBuf> {
  let mut buf = vec![0u16; 512];
  // Bounded by the path's length: a retry grows `buf` to the length the
  // kernel asked for, so only a path renamed meanwhile retries again.
  loop {
    // SAFETY: `buf` is valid for `buf.len()` UTF-16 units.
    let len = unsafe {
      GetFinalPathNameByHandleW(handle, buf.as_mut_ptr(), buf.len() as u32, 0)
    } as usize;
    if len == 0 {
      return Err(io::Error::last_os_error());
    }
    if len < buf.len() {
      return Ok(PathBuf::from(OsString::from_wide(&buf[..len])));
    }
    buf.resize(len + 1, 0);
  }
}

/// `s` read as UTF-8, as [`Op`] says a backend reads it. Bytes that are
/// not UTF-8 name no Windows path.
fn os_str(s: &CStr) -> io::Result<&OsStr> {
  s.to_str().map(OsStr::new).map_err(|_| {
    io::Error::from_raw_os_error(ERROR_NO_UNICODE_TRANSLATION as i32)
  })
}

/// Resolves `path` relative to the directory `dir`, like the `*at` syscalls.
fn resolve(dir: &Resource, path: &CStr) -> io::Result<PathBuf> {
  let path = Path::new(os_str(path)?);
  if path.has_root() || handle_of(dir) == CWD_HANDLE {
    return Ok(path.to_path_buf());
  }
  Ok(final_path(handle_of(dir))?.join(path))
}

fn open_at(dir: &Resource, path: &CStr, flags: OpenFlags) -> io::Result<isize> {
  if !flags.reads() && !flags.writes() {
    return Err(io::Error::from_raw_os_error(ERROR_INVALID_PARAMETER as i32));
  }
  // Not told apart here: refused, not ignored.
  if flags.contains(OpenFlags::NOFOLLOW) {
    return Err(io::Error::from_raw_os_error(ERROR_NOT_SUPPORTED as i32));
  }
  let path = resolve(dir, path)?;
  let mut options = OpenOptions::new();
  // Directories can only be opened with backup semantics. std opens handles
  // non-inheritable, so they never leak into child processes.
  options
    .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
    .read(flags.reads())
    .write(flags.contains(OpenFlags::WRITE))
    .append(flags.contains(OpenFlags::APPEND))
    .truncate(flags.contains(OpenFlags::TRUNCATE));
  if flags.contains(OpenFlags::CREATE) {
    if flags.contains(OpenFlags::EXCLUSIVE) {
      options.create_new(true);
    } else {
      options.create(true);
    }
  }
  let file = options.open(path)?;
  if flags.contains(OpenFlags::DIRECTORY) && !file.metadata()?.is_dir() {
    return Err(io::Error::from_raw_os_error(ERROR_DIRECTORY as i32));
  }
  Ok(file.into_raw_handle() as isize)
}

fn stat(target: &StatTarget) -> io::Result<FileStat> {
  match target {
    StatTarget::Fd { fd } => stat_handle(handle_of(fd)),
    StatTarget::Path { dir_fd, path, follow_symlinks } => {
      let mut flags = FILE_FLAG_BACKUP_SEMANTICS;
      if !follow_symlinks {
        flags |= FILE_FLAG_OPEN_REPARSE_POINT;
      }
      let file = OpenOptions::new()
        .access_mode(0)
        .custom_flags(flags)
        .open(resolve(dir_fd, path)?)?;
      stat_handle(file.as_raw_handle())
    }
  }
}

/// 100-nanosecond intervals between 1601-01-01 and 1970-01-01.
const WINDOWS_TO_UNIX_EPOCH_TICKS: i64 = 116_444_736_000_000_000;
const TICKS_PER_SEC: i64 = 10_000_000;

fn file_time_from_ticks(ticks: i64) -> Option<FileTime> {
  if ticks == 0 {
    return None;
  }
  let unix_ticks = i128::from(ticks) - i128::from(WINDOWS_TO_UNIX_EPOCH_TICKS);
  let secs =
    i64::try_from(unix_ticks.div_euclid(i128::from(TICKS_PER_SEC))).ok()?;
  let rem = unix_ticks.rem_euclid(i128::from(TICKS_PER_SEC)) as u32;
  FileTime::new(secs, rem * 100)
}

fn file_time_from_win32(ft: FILETIME) -> Option<FileTime> {
  let raw = (u64::from(ft.dwHighDateTime) << 32) | u64::from(ft.dwLowDateTime);
  file_time_from_ticks(raw as i64)
}

fn win32_from_file_time(time: FileTime) -> Option<FILETIME> {
  if time.nanos >= 1_000_000_000 {
    return None;
  }
  let ticks = i128::from(time.secs)
    .checked_mul(i128::from(TICKS_PER_SEC))?
    .checked_add(i128::from(time.nanos / 100))?
    .checked_add(i128::from(WINDOWS_TO_UNIX_EPOCH_TICKS))?;
  let raw = u64::try_from(ticks).ok()?;
  if raw == 0 {
    return None;
  }
  Some(FILETIME {
    dwLowDateTime: raw as u32,
    dwHighDateTime: (raw >> 32) as u32,
  })
}

fn win32_now() -> Option<FILETIME> {
  match SystemTime::now().duration_since(SystemTime::UNIX_EPOCH) {
    Ok(dur) => win32_from_file_time(FileTime {
      secs: i64::try_from(dur.as_secs()).ok()?,
      nanos: dur.subsec_nanos(),
    }),
    Err(err) => {
      let before = err.duration();
      let secs = i64::try_from(before.as_secs()).ok()?;
      let nanos = before.subsec_nanos();
      let ft = if nanos == 0 {
        FileTime { secs: -secs, nanos: 0 }
      } else {
        FileTime { secs: -secs - 1, nanos: 1_000_000_000 - nanos }
      };
      win32_from_file_time(ft)
    }
  }
}

fn win32_from_update(update: FileTimeUpdate) -> io::Result<Option<FILETIME>> {
  let invalid = || io::Error::from_raw_os_error(ERROR_INVALID_PARAMETER as i32);
  match update {
    FileTimeUpdate::Omit => Ok(None),
    FileTimeUpdate::Now => win32_now().map(Some).ok_or_else(invalid),
    FileTimeUpdate::At(time) => {
      win32_from_file_time(time).map(Some).ok_or_else(invalid)
    }
  }
}

fn set_times(
  target: &SetTimesTarget,
  accessed: FileTimeUpdate,
  modified: FileTimeUpdate,
) -> io::Result<()> {
  let accessed = win32_from_update(accessed)?;
  let modified = win32_from_update(modified)?;
  let apply = |handle: HANDLE| -> io::Result<()> {
    let atime_ptr =
      accessed.as_ref().map_or(ptr::null(), |ft| ft as *const FILETIME);
    let mtime_ptr =
      modified.as_ref().map_or(ptr::null(), |ft| ft as *const FILETIME);
    // SAFETY: `atime_ptr` and `mtime_ptr` are null or point to live `FILETIME`s.
    let ok = unsafe { SetFileTime(handle, ptr::null(), atime_ptr, mtime_ptr) };
    if ok == FALSE { Err(io::Error::last_os_error()) } else { Ok(()) }
  };
  match target {
    SetTimesTarget::Fd { fd } => apply(handle_of(fd)),
    SetTimesTarget::Path { dir_fd, path, follow_symlinks } => {
      let mut flags = FILE_FLAG_BACKUP_SEMANTICS;
      if !follow_symlinks {
        flags |= FILE_FLAG_OPEN_REPARSE_POINT;
      }
      let file = OpenOptions::new()
        .access_mode(FILE_WRITE_ATTRIBUTES)
        .custom_flags(flags)
        .open(resolve(dir_fd, path)?)?;
      apply(file.as_raw_handle())
    }
  }
}

fn stat_handle(handle: HANDLE) -> io::Result<FileStat> {
  // SAFETY: the `File` only borrows `handle`; `ManuallyDrop` keeps it open.
  let file = ManuallyDrop::new(unsafe { File::from_raw_handle(handle) });
  let metadata = file.metadata()?;
  // SAFETY: plain old data.
  let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { mem::zeroed() };
  // SAFETY: `info` is valid output storage.
  let has_info =
    unsafe { GetFileInformationByHandle(handle, &mut info) } != FALSE;
  let (nlink, dev, ino, mut accessed, mut modified) = if has_info {
    (
      info.nNumberOfLinks as u64,
      Some(u64::from(info.dwVolumeSerialNumber)),
      Some(
        (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
      ),
      file_time_from_win32(info.ftLastAccessTime),
      file_time_from_win32(info.ftLastWriteTime),
    )
  } else {
    (1, None, None, None, None)
  };
  let mut changed = None;
  // SAFETY: plain old data.
  let mut basic: FILE_BASIC_INFO = unsafe { mem::zeroed() };
  // SAFETY: `basic` is valid output storage for `FileBasicInfo`.
  let has_basic = unsafe {
    GetFileInformationByHandleEx(
      handle,
      FileBasicInfo,
      (&mut basic as *mut FILE_BASIC_INFO).cast(),
      mem::size_of::<FILE_BASIC_INFO>() as u32,
    )
  } != FALSE;
  if has_basic {
    accessed = file_time_from_ticks(basic.LastAccessTime);
    modified = file_time_from_ticks(basic.LastWriteTime);
    changed = file_time_from_ticks(basic.ChangeTime);
  }

  let file_type = metadata.file_type();
  let (file_type, type_bits) = if file_type.is_symlink() {
    (FileType::Symlink, 0o120000)
  } else if file_type.is_dir() {
    (FileType::Directory, 0o040000)
  } else {
    (FileType::File, 0o100000)
  };
  let mut permissions =
    if metadata.permissions().readonly() { 0o444 } else { 0o644 };
  if file_type == FileType::Directory {
    permissions |= 0o111;
  }
  Ok(FileStat {
    file_type,
    size: metadata.len(),
    permissions,
    mode: type_bits | permissions,
    nlink,
    uid: 0,
    gid: 0,
    dev,
    ino,
    accessed,
    modified,
    changed,
  })
}

/// Continuation state for `ReadDir`, kept in the op's opaque slot.
struct DirState {
  iter: fs::ReadDir,
  pending: Option<(OsString, Option<FileType>)>,
}

/// # Safety
///
/// `state` must come from `Box::into_raw(Box<DirState>)` in `read_dir`.
unsafe fn drop_dir_state(state: *mut ()) {
  // SAFETY: guaranteed by the caller.
  drop(unsafe { Box::from_raw(state.cast::<DirState>()) });
}

fn read_dir(
  dir: &Resource,
  raw: &mut [u8],
  out: &mut [DirEntryRef],
  opaque: &mut *mut (),
  opaque_drop: &mut Option<OpaqueDropFn>,
) -> io::Result<ReadDirResult> {
  if opaque.is_null() {
    let iter = fs::read_dir(final_path(handle_of(dir))?)?;
    *opaque = Box::into_raw(Box::new(DirState { iter, pending: None })).cast();
    // SAFETY: `drop_dir_state` frees the directory state this backend allocated.
    *opaque_drop = Some(unsafe { OpaqueDropFn::new(drop_dir_state) });
  }
  // SAFETY: `opaque` was set from a `Box<DirState>` above or on a prior call.
  let state = unsafe { &mut *opaque.cast::<DirState>() };

  let mut written = 0;
  let mut raw_written = 0;
  let mut eof = false;
  // Bounded by `out.len()`: each pass fills one entry or ends the loop.
  loop {
    let (name, file_type) = match state.pending.take() {
      Some(entry) => entry,
      None => match state.iter.next() {
        None => {
          eof = true;
          break;
        }
        Some(entry) => {
          let entry = entry?;
          let file_type = entry.file_type().ok().map(|ty| {
            if ty.is_symlink() {
              FileType::Symlink
            } else if ty.is_dir() {
              FileType::Directory
            } else {
              FileType::File
            }
          });
          (entry.file_name(), file_type)
        }
      },
    };
    let bytes = name.as_encoded_bytes();
    if written == out.len() || raw_written + bytes.len() > raw.len() {
      state.pending = Some((name, file_type));
      break;
    }
    raw[raw_written..raw_written + bytes.len()].copy_from_slice(bytes);
    out[written] = DirEntryRef {
      name_offset: raw_written as u32,
      name_len: bytes.len() as u16,
      file_type,
      ino: None,
    };
    raw_written += bytes.len();
    written += 1;
  }

  if eof {
    // SAFETY: `opaque` holds the `DirState` created above.
    unsafe { drop_dir_state(*opaque) };
    *opaque = ptr::null_mut();
    *opaque_drop = None;
  }
  Ok(ReadDirResult { entries: written, raw_written, eof })
}

fn link_at(
  kind: LinkKind,
  source_dir: &Resource,
  source: &CStr,
  new_dir: &Resource,
  new: &CStr,
) -> io::Result<()> {
  let new = resolve(new_dir, new)?;
  match kind {
    LinkKind::Hard => fs::hard_link(resolve(source_dir, source)?, new),
    LinkKind::Soft => {
      // Windows distinguishes file and directory symlinks; pick by what the
      // target currently is, relative to the link's own directory.
      let source = os_str(source)?;
      let target = new.parent().unwrap_or(Path::new("")).join(source);
      if target.is_dir() {
        std::os::windows::fs::symlink_dir(source, new)
      } else {
        std::os::windows::fs::symlink_file(source, new)
      }
    }
  }
}

fn spawn(spec: &SpawnSpec) -> io::Result<isize> {
  let mut command = std::process::Command::new(os_str(&spec.program)?);
  // `args[0]` is the conventional program name (as for `posix_spawn`);
  // `Command` supplies its own.
  for arg in spec.args.iter().skip(1) {
    command.arg(os_str(arg)?);
  }
  if let Some(env) = &spec.env {
    command.env_clear();
    for var in env {
      let var = os_str(var)?;
      let bytes = var.as_encoded_bytes();
      let split = bytes.iter().position(|&b| b == b'=').unwrap_or(bytes.len());
      // SAFETY: splitting at an ASCII byte keeps both halves valid encoded
      // `OsStr` data, as documented for `as_encoded_bytes`.
      let (key, value) = unsafe {
        (
          OsStr::from_encoded_bytes_unchecked(&bytes[..split]),
          OsStr::from_encoded_bytes_unchecked(
            bytes.get(split + 1..).unwrap_or_default(),
          ),
        )
      };
      command.env(key, value);
    }
  }
  Ok(command.spawn()?.id() as isize)
}

#[cfg(test)]
mod tests {
  use std::ffi::OsString;
  use std::sync::atomic::Ordering;
  use std::time::Duration;

  use super::*;
  use crate::backend::Tracked;
  use crate::backend::op::BorrowedOp;

  /// A failed `PostQueuedCompletionStatus` used to drop the only copy of a
  /// finished blocking job. The operation never completed,
  /// `blocking_in_flight` stayed high, and `wait(None)` could block forever.
  /// The bounded wait here fails the assertion instead of hanging the suite.
  #[test]
  #[cfg_attr(miri, ignore = "needs a real backend")]
  fn a_refused_post_still_reports_the_blocking_job() {
    let mut backend = Tracked::new(Iocp::new());
    backend.init(8).unwrap();
    backend.backend_mut().refuse_blocking_posts.store(1, Ordering::SeqCst);

    let mut cwd = OsString::new();
    // SAFETY: `cwd` outlives the `OpCompleted` collected below.
    unsafe { backend.push(1, BorrowedOp::getcwd(&mut cwd)) };

    let mut completed = Vec::new();
    backend.wait(Some(Duration::from_secs(5)), &mut completed).unwrap();
    assert_eq!(completed.len(), 1, "the refused post must still be reported");
    assert_eq!(completed[0].registration_id(), 1);
    assert_eq!(completed[0].result(), 0);
    assert!(!completed[0].is_cancelled());
    assert!(!cwd.is_empty());
    assert_eq!(backend.backend().blocking_in_flight, 0);
    assert_eq!(
      backend.backend().refuse_blocking_posts.load(Ordering::SeqCst),
      0,
      "the worker must have taken the refused post",
    );
  }
}
