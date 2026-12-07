use std::collections::HashSet;
use std::ffi::{CStr, CString, OsStr, OsString};
use std::fs::{self, File, OpenOptions};
use std::io;
use std::mem::{self, ManuallyDrop};
use std::os::windows::ffi::OsStringExt;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, IntoRawHandle};
use std::path::{Path, PathBuf};
use std::ptr;
#[cfg(test)]
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Once, mpsc};
use std::thread;
use std::time::{Duration, Instant as StdInstant, SystemTime};

use windows_sys::Win32::Foundation::{
  CloseHandle, ERROR_BROKEN_PIPE, ERROR_DIRECTORY, ERROR_HANDLE_EOF,
  ERROR_INSUFFICIENT_BUFFER, ERROR_INVALID_PARAMETER, ERROR_IO_PENDING,
  ERROR_NO_UNICODE_TRANSLATION, ERROR_NOT_SUPPORTED, ERROR_OPERATION_ABORTED,
  FALSE, FILETIME, GetLastError, HANDLE, INVALID_HANDLE_VALUE, NO_ERROR, TRUE,
  WAIT_TIMEOUT,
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

use crate::ErrorStdExt;
use crate::alloc::AllocHandle;
use crate::backend::IoBackend;
use crate::backend::impls::errno::{
  decode_raw_result, from_os_code, monotonic_now,
};
use crate::backend::impls::native::{
  WINDOWS_CWD, from_raw_handle_val, os_raw_close, target_handle, to_raw_handle,
};
use crate::backend::impls::sockaddr::{
  SockLen, Storage, net_addr_from_storage, net_addr_to_storage,
  socket_addr_to_storage, socket_to_raw,
};
use crate::backend::sys::{
  Caps, Completions, Cqe, CqeFlags, DirEntryRef, FileStat, FileTime,
  FileTimeUpdate, FileType, Link, LinkKind, NetAddr, OpId, OpaqueDropFn,
  OpenFlags, PathOrFd, ReadDirBuf, ReadDirResult, ReadFlags, RecvFlags,
  SendFlags, ShutdownHow, SockDomain, SockProto, SockType, Submission, SysOp,
  UnlinkKind, WriteFlags, is_valid_file_offset, is_valid_file_time,
};
use crate::buf::{BufSlice, BufSliceMut};
use crate::error::{Error, Result};
use crate::handle::{OpTarget, RawCloseFn};
use crate::time::Instant;

const NOTIFY_KEY: usize = usize::MAX;
const BLOCKING_KEY: usize = usize::MAX - 1;
const ACCEPT_ADDR_LEN: usize = mem::size_of::<Storage>() + 16;
const ENTRIES_MAX: usize = 256;
const DRAIN_GRACE: Duration = Duration::from_millis(500);
const STATUS_CANCELLED: u32 = 0xC000_0120;
const WINDOWS_TO_UNIX_EPOCH_TICKS: i64 = 116_444_736_000_000_000;
const TICKS_PER_SEC: i64 = 10_000_000;

type ConnectExFn = unsafe extern "system" fn(
  ws::SOCKET,
  *const ws::SOCKADDR,
  i32,
  *const std::ffi::c_void,
  u32,
  *mut u32,
  *mut OVERLAPPED,
) -> i32;

#[repr(C)]
struct Overlapped {
  ov: OVERLAPPED,
  id: OpId,
  socket: ws::SOCKET,
  kind: AsyncKind,
  bufs: Vec<ws::WSABUF>,
  flags: u32,
  addr: Storage,
  addr_len: i32,
  recv_flags: Option<u32>,
  cancelled: bool,
}

#[allow(clippy::large_enum_variant)]
enum AsyncKind {
  Transfer,
  RecvFrom {
    out: *mut Option<NetAddr>,
  },
  Accept {
    accepted: ws::SOCKET,
    peer_out: Option<*mut Option<NetAddr>>,
    buf: [u8; 2 * ACCEPT_ADDR_LEN],
  },
  Connect,
}

impl Overlapped {
  fn new(id: OpId, socket: ws::SOCKET, kind: AsyncKind) -> Box<Self> {
    Box::new(Self {
      // SAFETY: `OVERLAPPED` is plain old data; all-zero is initial state.
      ov: unsafe { mem::zeroed() },
      id,
      socket,
      kind,
      bufs: Vec::new(),
      flags: 0,
      // SAFETY: `Storage` is plain old data.
      addr: unsafe { mem::zeroed() },
      addr_len: mem::size_of::<Storage>() as i32,
      recv_flags: None,
      cancelled: false,
    })
  }

  fn aborted_with_another(&self) -> bool {
    !self.cancelled
      && self.recv_flags.is_some()
      && self.ov.Internal as u32 == STATUS_CANCELLED
  }
}

impl Drop for Overlapped {
  fn drop(&mut self) {
    if let AsyncKind::Accept { accepted, .. } = self.kind
      && accepted != ws::INVALID_SOCKET
    {
      // SAFETY: `accepted` is owned by `Overlapped` until handed out.
      unsafe { ws::closesocket(accepted) };
    }
  }
}

enum BlockingPath {
  Fd(HANDLE),
  Path { dir: HANDLE, path: CString, follow_symlinks: bool },
}

enum BlockingReq {
  Read {
    handle: HANDLE,
    bufs: Box<[(*mut u8, usize)]>,
    offset: Option<u64>,
  },
  Write {
    handle: HANDLE,
    bufs: Box<[(*mut u8, usize)]>,
    offset: Option<u64>,
  },
  Fsync {
    handle: HANDLE,
  },
  Ftruncate {
    handle: HANDLE,
    len: u64,
  },
  SetTimes {
    target: BlockingPath,
    accessed: FileTimeUpdate,
    modified: FileTimeUpdate,
  },
  OpenAt {
    dir: HANDLE,
    path: CString,
    flags: OpenFlags,
  },
  Stat {
    target: BlockingPath,
    out: *mut FileStat,
  },
  ReadDir {
    dir: HANDLE,
    buf: *mut ReadDirBuf,
  },
  UnlinkAt {
    dir: HANDLE,
    path: CString,
    kind: UnlinkKind,
  },
  RenameAt {
    old_dir: HANDLE,
    old_path: CString,
    new_dir: HANDLE,
    new_path: CString,
  },
  MkdirAt {
    dir: HANDLE,
    path: CString,
  },
  LinkAt {
    kind: LinkKind,
    source_dir: HANDLE,
    source_path: CString,
    new_dir: HANDLE,
    new_path: CString,
  },
  ReadlinkAt {
    dir: HANDLE,
    path: CString,
    ptr: *mut u8,
    len: usize,
  },
  GetCwd {
    ptr: *mut u8,
    len: usize,
  },
  Spawn {
    program: CString,
    args: Vec<CString>,
    env: Option<Vec<CString>>,
  },
}

struct BlockingJob {
  id: OpId,
  creates_handle: bool,
  req: BlockingReq,
}

// SAFETY: pointers in `BlockingJob` refer to pinned operation memory kept alive
// until `BlockingDone` is reaped on the completion port thread, and `Iocp::drop`
// joins all worker threads before returning.
unsafe impl Send for BlockingJob {}

struct BlockingDone {
  id: OpId,
  creates_handle: bool,
  result: isize,
}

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
    let port_val = port as usize;
    let workers = (0..threads)
      .map(|i| {
        let rx = Arc::clone(&rx);
        let shutting_down = Arc::clone(&shutting_down);
        #[cfg(test)]
        let refuse_posts = Arc::clone(&refuse_posts);
        thread::Builder::new().name(format!("lio-iocp-blocking-{i}")).spawn(
          move || {
            worker_loop(
              port_val as HANDLE,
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

  fn shutdown(&mut self) {
    self.shutting_down.store(true, Ordering::SeqCst);
    self.jobs = None;
    while self.workers.iter().any(|w| !w.is_finished()) {
      for worker in &self.workers {
        if !worker.is_finished() {
          // SAFETY: thread handle stays valid while `JoinHandle` is held.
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
  loop {
    let job = match rx.lock() {
      Ok(guard) => guard.recv(),
      Err(_) => return,
    };
    let Ok(BlockingJob { id, creates_handle, req }) = job else {
      return;
    };
    if shutting_down.load(Ordering::SeqCst) {
      continue;
    }
    let result = run_blocking(req);
    let mut done = Box::new(BlockingDone { id, creates_handle, result });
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
      // SAFETY: `queue_blocking_done` returned `false`, leaving ownership here.
      done = unsafe { Box::from_raw(raw) };
      thread::sleep(Duration::from_millis(1));
    }
  }
}

fn queue_blocking_done(
  port: HANDLE,
  done: *mut BlockingDone,
  #[cfg(test)] refuse_posts: &AtomicUsize,
) -> bool {
  #[cfg(test)]
  if refuse_posts
    .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
    .is_ok()
  {
    return false;
  }
  // SAFETY: `done` is a boxed `BlockingDone` transferred to `port` on `true`.
  unsafe {
    PostQueuedCompletionStatus(port, 0, BLOCKING_KEY, done.cast()) != FALSE
  }
}

#[inline]
fn neg(code: u32) -> isize {
  -(code as isize)
}

#[inline]
fn last_error() -> isize {
  // SAFETY: reads calling thread's Win32 error.
  neg(unsafe { GetLastError() })
}

#[inline]
fn last_wsa_error() -> isize {
  // SAFETY: reads calling thread's Winsock error.
  -(unsafe { ws::WSAGetLastError() } as isize)
}

#[inline]
fn io_error(err: io::Error) -> isize {
  -(err.raw_os_error().unwrap_or(ERROR_INVALID_PARAMETER as i32) as isize)
}

fn probe_socket(socket: ws::SOCKET) -> core::result::Result<i32, isize> {
  let mut ty = 0i32;
  let mut len = mem::size_of::<i32>() as i32;
  // SAFETY: `ty` and `len` are valid output storage for `SO_TYPE`.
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

#[inline]
fn complete_raw(
  done: &mut Completions<'_>,
  id: OpId,
  raw_res: isize,
  creates_handle: bool,
) {
  let result = if creates_handle && raw_res >= 0 {
    let raw = from_raw_handle_val(raw_res as usize as HANDLE);
    Ok(raw.0 as usize)
  } else {
    decode_raw_result(raw_res)
  };
  done.push(Cqe { id, result, flags: CqeFlags::empty(), aux: 0 });
}

pub struct Iocp {
  port: HANDLE,
  in_flight: HashSet<usize>,
  by_id: Vec<Option<usize>>,
  entries: Vec<OVERLAPPED_ENTRY>,
  connect_ex: Option<ConnectExFn>,
  pool: Option<BlockingPool>,
  blocking_in_flight: usize,
  immediate_ready: bool,
  #[cfg(test)]
  refuse_blocking_posts: Arc<AtomicUsize>,
  fine_timer: bool,
}

impl Default for Iocp {
  fn default() -> Self {
    Self {
      port: ptr::null_mut(),
      in_flight: HashSet::new(),
      by_id: Vec::new(),
      entries: Vec::new(),
      connect_ex: None,
      pool: None,
      blocking_in_flight: 0,
      immediate_ready: false,
      #[cfg(test)]
      refuse_blocking_posts: Arc::new(AtomicUsize::new(0)),
      fine_timer: false,
    }
  }
}

impl Iocp {
  pub fn new() -> Self {
    Self::default()
  }

  pub fn notify(&self) -> io::Result<()> {
    // SAFETY: posting a wakeup packet with null `OVERLAPPED` is always valid.
    let ok = unsafe {
      PostQueuedCompletionStatus(self.port, 0, NOTIFY_KEY, ptr::null())
    };
    if ok == FALSE { Err(io::Error::last_os_error()) } else { Ok(()) }
  }

  fn set_by_id(&mut self, id: OpId, ptr_val: usize) {
    let idx = id.0 as usize;
    if idx >= self.by_id.len() {
      self.by_id.resize(idx + 1, None);
    }
    self.by_id[idx] = Some(ptr_val);
  }

  fn take_by_id(&mut self, id: OpId) -> Option<usize> {
    self.by_id.get_mut(id.0 as usize)?.take()
  }

  fn associate(&self, handle: HANDLE) -> core::result::Result<(), isize> {
    // SAFETY: kernel validates `handle` when associating with `self.port`.
    let port = unsafe { CreateIoCompletionPort(handle, self.port, 0, 0) };
    if !port.is_null() {
      return Ok(());
    }
    // SAFETY: reads calling thread's Win32 error.
    match unsafe { GetLastError() } {
      ERROR_INVALID_PARAMETER => Ok(()),
      code => Err(neg(code)),
    }
  }

  fn track(&mut self, state: Box<Overlapped>, started: bool) -> Option<isize> {
    if !started {
      // SAFETY: reads calling thread's Winsock error.
      let code = unsafe { ws::WSAGetLastError() };
      if code != ws::WSA_IO_PENDING {
        return Some(-(code as isize));
      }
    }
    let id = state.id;
    let ptr_val = Box::into_raw(state) as usize;
    self.in_flight.insert(ptr_val);
    self.set_by_id(id, ptr_val);
    None
  }

  fn offload(
    &mut self,
    id: OpId,
    creates_handle: bool,
    req: BlockingReq,
  ) -> Option<isize> {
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
    let Some(jobs) = self.pool.as_ref().and_then(|p| p.jobs.as_ref()) else {
      return Some(neg(ERROR_NOT_SUPPORTED));
    };
    if jobs.send(BlockingJob { id, creates_handle, req }).is_err() {
      return Some(neg(ERROR_NOT_SUPPORTED));
    }
    self.blocking_in_flight += 1;
    None
  }

  fn submit_one(
    &mut self,
    sub: &Submission<'_>,
    done: &mut Completions<'_>,
  ) -> Option<bool> {
    if sub.target_slot.is_some() {
      self.immediate_ready = true;
      done.push(Cqe::err(sub.id, Error::unsupported()));
      return Some(false);
    }
    let (res, creates_handle) = match &sub.op {
      SysOp::Nop => (Some(0), false),
      SysOp::Read { fd, bufs, offset, flags } => {
        (self.submit_read(sub.id, *fd, bufs, *offset, *flags), false)
      }
      SysOp::Write { fd, bufs, offset, flags } => {
        (self.submit_write(sub.id, *fd, bufs, *offset, *flags), false)
      }
      SysOp::Recv { fd, bufs, from, flags } => {
        let out = from.as_ref().map(|r| r.as_mut_ptr());
        (self.submit_recv(sub.id, *fd, bufs, out, *flags), false)
      }
      SysOp::Send { fd, bufs, to, flags } => {
        (self.submit_send(sub.id, *fd, bufs, *to, *flags), false)
      }
      SysOp::Accept { fd, peer } => {
        let out = peer.as_ref().map(|r| r.as_mut_ptr());
        (self.start_accept(sub.id, *fd, out), true)
      }
      SysOp::Connect { fd, addr } => {
        (self.start_connect(sub.id, *fd, *addr), false)
      }
      other => self.submit_other(sub.id, other),
    };
    if let Some(raw_res) = res {
      self.immediate_ready = true;
      complete_raw(done, sub.id, raw_res, creates_handle);
      Some(raw_res >= 0)
    } else {
      None
    }
  }

  fn submit_other(
    &mut self,
    id: OpId,
    op: &SysOp<'_>,
  ) -> (Option<isize>, bool) {
    match op {
      SysOp::Socket { domain, ty, proto } => {
        (Some(submit_socket(*domain, *ty, *proto)), true)
      }
      SysOp::Bind { fd, addr } => (Some(submit_bind(*fd, *addr)), false),
      SysOp::Listen { fd, backlog } => {
        let Ok(h) = target_handle(*fd) else {
          return (Some(neg(ERROR_NOT_SUPPORTED)), false);
        };
        // SAFETY: `listen` takes socket value and backlog integer.
        let rc = unsafe { ws::listen(h as ws::SOCKET, *backlog) };
        (Some(if rc == 0 { 0 } else { last_wsa_error() }), false)
      }
      SysOp::Shutdown { fd, how } => {
        let Ok(h) = target_handle(*fd) else {
          return (Some(neg(ERROR_NOT_SUPPORTED)), false);
        };
        let how = match how {
          ShutdownHow::Read => ws::SD_RECEIVE,
          ShutdownHow::Write => ws::SD_SEND,
          ShutdownHow::Both => ws::SD_BOTH,
        };
        // SAFETY: `shutdown` takes socket value and mode integer.
        let rc = unsafe { ws::shutdown(h as ws::SOCKET, how) };
        (Some(if rc == 0 { 0 } else { last_wsa_error() }), false)
      }
      SysOp::SockName { fd, peer, out } => (
        Some(crate::backend::impls::sockaddr::exec_sock_name(
          *fd,
          *peer,
          out.as_mut_ptr(),
        )),
        false,
      ),
      other => self.submit_blocking(id, other),
    }
  }

  fn to_blocking_path(
    target: PathOrFd<'_>,
  ) -> core::result::Result<BlockingPath, isize> {
    match target {
      PathOrFd::Fd(fd) => {
        let h = target_handle(fd).map_err(|_| neg(ERROR_NOT_SUPPORTED))?;
        Ok(BlockingPath::Fd(h))
      }
      PathOrFd::Path { dir, path, follow_symlinks } => Ok(BlockingPath::Path {
        dir: to_raw_handle(dir),
        path: path.to_owned(),
        follow_symlinks,
      }),
    }
  }

  fn submit_blocking(
    &mut self,
    id: OpId,
    op: &SysOp<'_>,
  ) -> (Option<isize>, bool) {
    match op {
      SysOp::Fsync { fd, .. } => match target_handle(*fd) {
        Ok(handle) => {
          (self.offload(id, false, BlockingReq::Fsync { handle }), false)
        }
        Err(_) => (Some(neg(ERROR_NOT_SUPPORTED)), false),
      },
      SysOp::Ftruncate { fd, len } => {
        if !is_valid_file_offset(Some(*len)) {
          return (Some(neg(ERROR_INVALID_PARAMETER)), false);
        }
        let Ok(handle) = target_handle(*fd) else {
          return (Some(neg(ERROR_NOT_SUPPORTED)), false);
        };
        if let Err(code) = check_handle(handle) {
          return (Some(code), false);
        }
        (
          self.offload(id, false, BlockingReq::Ftruncate { handle, len: *len }),
          false,
        )
      }
      SysOp::SetTimes { target, accessed, modified } => {
        if !is_valid_file_time(*accessed) || !is_valid_file_time(*modified) {
          return (Some(neg(ERROR_INVALID_PARAMETER)), false);
        }
        let bp = match Self::to_blocking_path(*target) {
          Ok(bp) => bp,
          Err(code) => return (Some(code), false),
        };
        if let BlockingPath::Fd(h) = bp
          && let Err(code) = check_handle(h)
        {
          return (Some(code), false);
        }
        let req = BlockingReq::SetTimes {
          target: bp,
          accessed: *accessed,
          modified: *modified,
        };
        (self.offload(id, false, req), false)
      }
      SysOp::OpenAt { dir, path, flags, .. } => {
        let req = BlockingReq::OpenAt {
          dir: to_raw_handle(*dir),
          path: (*path).to_owned(),
          flags: *flags,
        };
        (self.offload(id, true, req), true)
      }
      SysOp::Stat { target, out } => match Self::to_blocking_path(*target) {
        Ok(bp) => {
          let req = BlockingReq::Stat { target: bp, out: out.as_mut_ptr() };
          (self.offload(id, false, req), false)
        }
        Err(code) => (Some(code), false),
      },
      other => self.submit_blocking_path(id, other),
    }
  }

  fn submit_blocking_path(
    &mut self,
    id: OpId,
    op: &SysOp<'_>,
  ) -> (Option<isize>, bool) {
    let req = match op {
      SysOp::ReadDir { fd, buf } => match target_handle(*fd) {
        Ok(dir) => BlockingReq::ReadDir { dir, buf: buf.as_mut_ptr() },
        Err(_) => return (Some(neg(ERROR_NOT_SUPPORTED)), false),
      },
      SysOp::UnlinkAt { dir, path, kind } => BlockingReq::UnlinkAt {
        dir: to_raw_handle(*dir),
        path: (*path).to_owned(),
        kind: *kind,
      },
      SysOp::RenameAt { old_dir, old_path, new_dir, new_path } => {
        BlockingReq::RenameAt {
          old_dir: to_raw_handle(*old_dir),
          old_path: (*old_path).to_owned(),
          new_dir: to_raw_handle(*new_dir),
          new_path: (*new_path).to_owned(),
        }
      }
      SysOp::MkdirAt { dir, path, .. } => BlockingReq::MkdirAt {
        dir: to_raw_handle(*dir),
        path: (*path).to_owned(),
      },
      SysOp::LinkAt { kind, source_dir, source_path, new_dir, new_path } => {
        BlockingReq::LinkAt {
          kind: *kind,
          source_dir: to_raw_handle(*source_dir),
          source_path: (*source_path).to_owned(),
          new_dir: to_raw_handle(*new_dir),
          new_path: (*new_path).to_owned(),
        }
      }
      SysOp::ReadlinkAt { dir, path, buf } => BlockingReq::ReadlinkAt {
        dir: to_raw_handle(*dir),
        path: (*path).to_owned(),
        ptr: buf.as_mut_ptr(),
        len: buf.len(),
      },
      SysOp::GetCwd { buf } => {
        BlockingReq::GetCwd { ptr: buf.as_mut_ptr(), len: buf.len() }
      }
      SysOp::Spawn { program, args, env } => BlockingReq::Spawn {
        program: (*program).to_owned(),
        args: args.iter().map(|s| (*s).to_owned()).collect(),
        env: env.map(|vars| vars.iter().map(|s| (*s).to_owned()).collect()),
      },
      _ => return (Some(neg(ERROR_NOT_SUPPORTED)), false),
    };
    (self.offload(id, false, req), false)
  }

  fn submit_read(
    &mut self,
    id: OpId,
    fd: OpTarget,
    bufs: &[BufSliceMut<'_>],
    offset: Option<u64>,
    flags: ReadFlags,
  ) -> Option<isize> {
    let Ok(handle) = target_handle(fd) else {
      return Some(neg(ERROR_NOT_SUPPORTED));
    };
    if !is_valid_file_offset(offset) {
      return Some(neg(ERROR_INVALID_PARAMETER));
    }
    if !flags.is_empty() {
      return Some(neg(ERROR_NOT_SUPPORTED));
    }
    let socket = handle as ws::SOCKET;
    if probe_socket(socket).is_ok() {
      let iter = bufs.iter().map(|b| (b.as_mut_ptr(), b.len()));
      return self.start_recv(id, socket, iter, 0, None);
    }
    if let Err(code) = check_handle(handle) {
      return Some(code);
    }
    let pairs: Box<[(*mut u8, usize)]> =
      bufs.iter().map(|b| (b.as_mut_ptr(), b.len())).collect();
    self.offload(id, false, BlockingReq::Read { handle, bufs: pairs, offset })
  }

  fn submit_write(
    &mut self,
    id: OpId,
    fd: OpTarget,
    bufs: &[BufSlice<'_>],
    offset: Option<u64>,
    flags: WriteFlags,
  ) -> Option<isize> {
    let Ok(handle) = target_handle(fd) else {
      return Some(neg(ERROR_NOT_SUPPORTED));
    };
    if !is_valid_file_offset(offset) {
      return Some(neg(ERROR_INVALID_PARAMETER));
    }
    if !flags.is_empty() {
      return Some(neg(ERROR_NOT_SUPPORTED));
    }
    let socket = handle as ws::SOCKET;
    if probe_socket(socket).is_ok() {
      let iter = bufs.iter().map(|b| (b.as_ptr().cast_mut(), b.len()));
      return self.start_send(id, socket, iter, 0, None);
    }
    if let Err(code) = check_handle(handle) {
      return Some(code);
    }
    let pairs: Box<[(*mut u8, usize)]> =
      bufs.iter().map(|b| (b.as_ptr().cast_mut(), b.len())).collect();
    self.offload(id, false, BlockingReq::Write { handle, bufs: pairs, offset })
  }

  fn submit_recv(
    &mut self,
    id: OpId,
    fd: OpTarget,
    bufs: &[BufSliceMut<'_>],
    from: Option<*mut Option<NetAddr>>,
    flags: RecvFlags,
  ) -> Option<isize> {
    let Ok(handle) = target_handle(fd) else {
      return Some(neg(ERROR_NOT_SUPPORTED));
    };
    let socket = handle as ws::SOCKET;
    if let Err(code) = probe_socket(socket) {
      return Some(code);
    }
    let iter = bufs.iter().map(|b| (b.as_mut_ptr(), b.len()));
    self.start_recv(id, socket, iter, recv_flags(flags), from)
  }

  fn submit_send(
    &mut self,
    id: OpId,
    fd: OpTarget,
    bufs: &[BufSlice<'_>],
    to: Option<NetAddr>,
    flags: SendFlags,
  ) -> Option<isize> {
    let Ok(handle) = target_handle(fd) else {
      return Some(neg(ERROR_NOT_SUPPORTED));
    };
    let socket = handle as ws::SOCKET;
    if let Err(code) = probe_socket(socket) {
      return Some(code);
    }
    let iter = bufs.iter().map(|b| (b.as_ptr().cast_mut(), b.len()));
    self.start_send(id, socket, iter, send_flags(flags), to)
  }

  fn start_recv(
    &mut self,
    id: OpId,
    socket: ws::SOCKET,
    bufs: impl Iterator<Item = (*mut u8, usize)>,
    flags: u32,
    from: Option<*mut Option<NetAddr>>,
  ) -> Option<isize> {
    if let Err(code) = self.associate(socket as HANDLE) {
      return Some(code);
    }
    let kind = match from {
      Some(out) => AsyncKind::RecvFrom { out },
      None => AsyncKind::Transfer,
    };
    let mut state = Overlapped::new(id, socket, kind);
    state.bufs = wsa_bufs(bufs);
    state.recv_flags = Some(flags);
    let rc = Self::issue_recv(&mut state);
    self.track(state, rc == 0)
  }

  fn issue_recv(state: &mut Overlapped) -> i32 {
    // SAFETY: `OVERLAPPED` is plain old data.
    state.ov = unsafe { mem::zeroed() };
    state.flags = state.recv_flags.unwrap_or(0);
    state.addr_len = mem::size_of::<Storage>() as i32;
    let is_from = matches!(state.kind, AsyncKind::RecvFrom { .. });
    // SAFETY: `state` stays boxed and pinned in `in_flight` until completion.
    unsafe {
      if is_from {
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
    id: OpId,
    socket: ws::SOCKET,
    bufs: impl Iterator<Item = (*mut u8, usize)>,
    flags: u32,
    to: Option<NetAddr>,
  ) -> Option<isize> {
    if let Err(code) = self.associate(socket as HANDLE) {
      return Some(code);
    }
    let mut state = Overlapped::new(id, socket, AsyncKind::Transfer);
    state.bufs = wsa_bufs(bufs);
    if let Some(addr) = to {
      match net_addr_to_storage(addr) {
        Ok((st, len)) => {
          state.addr = st;
          state.addr_len = len;
        }
        Err(err) => {
          return Some(
            -(err.raw_os_error().unwrap_or(ERROR_INVALID_PARAMETER as i32)
              as isize),
          );
        }
      }
    }
    let state_ptr: *mut Overlapped = &mut *state;
    // SAFETY: `state` stays boxed and pinned in `in_flight` until completion.
    let rc = unsafe {
      let s = &mut *state_ptr;
      if to.is_some() {
        ws::WSASendTo(
          socket,
          s.bufs.as_ptr(),
          s.bufs.len() as u32,
          ptr::null_mut(),
          flags,
          (&s.addr as *const Storage).cast(),
          s.addr_len,
          &mut s.ov,
          None,
        )
      } else {
        ws::WSASend(
          socket,
          s.bufs.as_ptr(),
          s.bufs.len() as u32,
          ptr::null_mut(),
          flags,
          &mut s.ov,
          None,
        )
      }
    };
    self.track(state, rc == 0)
  }

  fn start_accept(
    &mut self,
    id: OpId,
    fd: OpTarget,
    peer_out: Option<*mut Option<NetAddr>>,
  ) -> Option<isize> {
    let Ok(handle) = target_handle(fd) else {
      return Some(neg(ERROR_NOT_SUPPORTED));
    };
    let listener = handle as ws::SOCKET;
    if let Err(code) = probe_socket(listener) {
      return Some(code);
    }
    let family = match local_addr(listener) {
      Ok((storage, _)) => storage.ss_family as i32,
      Err(code) => return Some(code),
    };
    // SAFETY: plain socket creation with no pointers.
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
    let mut state = Overlapped::new(
      id,
      listener,
      AsyncKind::Accept { accepted, peer_out, buf: [0; 2 * ACCEPT_ADDR_LEN] },
    );
    if let Err(code) = self.associate(listener as HANDLE) {
      return Some(code);
    }
    let state_ptr: *mut Overlapped = &mut *state;
    let mut received = 0u32;
    // SAFETY: `buf` and `ov` live in `state` until completion.
    let ok = unsafe {
      let s = &mut *state_ptr;
      let AsyncKind::Accept { buf, .. } = &mut s.kind else { unreachable!() };
      ws::AcceptEx(
        listener,
        accepted,
        buf.as_mut_ptr().cast(),
        0,
        ACCEPT_ADDR_LEN as u32,
        ACCEPT_ADDR_LEN as u32,
        &mut received,
        &mut s.ov,
      )
    };
    self.track(state, ok != FALSE)
  }

  fn start_connect(
    &mut self,
    id: OpId,
    fd: OpTarget,
    addr: NetAddr,
  ) -> Option<isize> {
    let Ok(handle) = target_handle(fd) else {
      return Some(neg(ERROR_NOT_SUPPORTED));
    };
    let socket = handle as ws::SOCKET;
    let sock_type = match probe_socket(socket) {
      Ok(ty) => ty,
      Err(code) => return Some(code),
    };
    let (storage, len) = match net_addr_to_storage(addr) {
      Ok(pair) => pair,
      Err(err) => {
        return Some(
          -(err.raw_os_error().unwrap_or(ERROR_INVALID_PARAMETER as i32)
            as isize),
        );
      }
    };
    if matches!(addr, NetAddr::Unix { .. }) || sock_type == ws::SOCK_DGRAM {
      // SAFETY: `storage` holds a valid socket address of `len` bytes.
      let rc = unsafe {
        ws::connect(socket, (&storage as *const Storage).cast(), len)
      };
      return Some(if rc == 0 { 0 } else { last_wsa_error() });
    }
    if let Err(code) = ensure_bound(socket, storage.ss_family) {
      return Some(code);
    }
    let connect_ex = match self.connect_ex(socket) {
      Ok(f) => f,
      Err(code) => return Some(code),
    };
    if let Err(code) = self.associate(socket as HANDLE) {
      return Some(code);
    }
    let mut state = Overlapped::new(id, socket, AsyncKind::Connect);
    state.addr = storage;
    state.addr_len = len;
    let state_ptr: *mut Overlapped = &mut *state;
    // SAFETY: `state` stays boxed and pinned until completion.
    let ok = unsafe {
      let s = &mut *state_ptr;
      connect_ex(
        socket,
        (&s.addr as *const Storage).cast(),
        s.addr_len,
        ptr::null(),
        0,
        ptr::null_mut(),
        &mut s.ov,
      )
    };
    self.track(state, ok != FALSE)
  }

  fn connect_ex(
    &mut self,
    socket: ws::SOCKET,
  ) -> core::result::Result<ConnectExFn, isize> {
    if let Some(f) = self.connect_ex {
      return Ok(f);
    }
    let guid = ws::WSAID_CONNECTEX;
    let mut func: ws::LPFN_CONNECTEX = None;
    let mut bytes = 0u32;
    // SAFETY: in/out buffers match `SIO_GET_EXTENSION_FUNCTION_POINTER` ABI.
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

  fn finish(&mut self, mut state: Box<Overlapped>) -> (isize, bool) {
    let mut bytes = 0u32;
    let mut flags = 0u32;
    // SAFETY: completion packet arrived, so `WSAGetOverlappedResult` is non-blocking.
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
      // SAFETY: reads calling thread's Winsock error.
      let code = unsafe { ws::WSAGetLastError() };
      let truncated = code == ws::WSAEMSGSIZE
        && matches!(
          state.kind,
          AsyncKind::Transfer | AsyncKind::RecvFrom { .. }
        );
      if !truncated {
        return (-(code as isize), false);
      }
    }
    match &mut state.kind {
      AsyncKind::Transfer => (bytes as isize, false),
      AsyncKind::RecvFrom { out } => {
        if let Ok(addr) = net_addr_from_storage(&state.addr, state.addr_len) {
          // SAFETY: `out` points to live operation-owned output storage.
          unsafe { **out = Some(addr) };
        }
        (bytes as isize, false)
      }
      AsyncKind::Accept { accepted, peer_out, .. } => {
        (Self::finish_accept(state.socket, accepted, *peer_out), true)
      }
      AsyncKind::Connect => (Self::finish_connect(state.socket), false),
    }
  }

  fn finish_accept(
    listener: ws::SOCKET,
    accepted: &mut ws::SOCKET,
    peer_out: Option<*mut Option<NetAddr>>,
  ) -> isize {
    assert_ne!(*accepted, ws::INVALID_SOCKET);
    // SAFETY: `listener` is a valid `SOCKET` handle value.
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
    if let Some(out) = peer_out
      && let Ok((storage, len)) = peer_addr(*accepted)
      && let Ok(addr) = net_addr_from_storage(&storage, len)
    {
      // SAFETY: `out` points to live operation-owned peer storage.
      unsafe { *out = Some(addr) };
    }
    mem::replace(accepted, ws::INVALID_SOCKET) as isize
  }

  fn finish_connect(socket: ws::SOCKET) -> isize {
    // SAFETY: `SO_UPDATE_CONNECT_CONTEXT` takes null option buffer.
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

  fn reap(
    &mut self,
    timeout: u32,
    mut done: Option<&mut Completions<'_>>,
  ) -> io::Result<bool> {
    let mut removed = 0u32;
    // SAFETY: `entries` has capacity `ENTRIES_MAX`.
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
      // SAFETY: reads calling thread's Win32 error.
      return match unsafe { GetLastError() } {
        WAIT_TIMEOUT => Ok(false),
        code => Err(io::Error::from_raw_os_error(code as i32)),
      };
    }
    assert!(removed as usize <= ENTRIES_MAX);
    // SAFETY: kernel initialized `removed` entries.
    unsafe { self.entries.set_len(removed as usize) };
    for entry in mem::take(&mut self.entries) {
      if entry.lpCompletionKey == BLOCKING_KEY {
        // SAFETY: workers post `Box<BlockingDone>` under `BLOCKING_KEY`.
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
      // SAFETY: `ptr` was created via `Box::into_raw` in `track`.
      let state = unsafe { Box::from_raw(ptr) };
      self.reap_overlapped(state, done.as_deref_mut());
    }
    self.entries = Vec::with_capacity(ENTRIES_MAX);
    Ok(true)
  }

  fn reap_blocking(
    &mut self,
    posted: BlockingDone,
    done: Option<&mut Completions<'_>>,
  ) {
    assert!(self.blocking_in_flight > 0);
    self.blocking_in_flight -= 1;
    if let Some(out) = done {
      complete_raw(out, posted.id, posted.result, posted.creates_handle);
    }
  }

  fn reap_overlapped(
    &mut self,
    mut state: Box<Overlapped>,
    done: Option<&mut Completions<'_>>,
  ) {
    let id = state.id;
    let _ = self.take_by_id(id);
    if state.aborted_with_another() {
      let rc = Self::issue_recv(&mut state);
      if let Some(res) = self.track(state, rc == 0)
        && let Some(out) = done
      {
        complete_raw(out, id, res, false);
      }
      return;
    }
    let cancelled = state.cancelled;
    let (res, creates_handle) = self.finish(state);
    let Some(out) = done else {
      return;
    };
    if cancelled && res == neg(ERROR_OPERATION_ABORTED) {
      out.push(Cqe::err(id, from_os_code(ERROR_OPERATION_ABORTED as i32)));
    } else {
      complete_raw(out, id, res, creates_handle);
    }
  }

  fn drain_in_flight(&mut self) {
    if self.port.is_null() {
      return;
    }
    if let Some(mut pool) = self.pool.take() {
      pool.shutdown();
    }
    for &ptr_val in &self.in_flight {
      let state = ptr_val as *mut Overlapped;
      // SAFETY: `state` is a live boxed `Overlapped` in `self.in_flight`.
      unsafe {
        (*state).cancelled = true;
        CancelIoEx((*state).socket as HANDLE, &(*state).ov);
      }
    }
    let deadline = StdInstant::now() + DRAIN_GRACE;
    while !self.in_flight.is_empty() {
      let rem = deadline.saturating_duration_since(StdInstant::now());
      if rem.is_zero() {
        break;
      }
      let ms = rem.as_millis().clamp(1, 100) as u32;
      if self.reap(ms, None).is_err() {
        break;
      }
    }
    while self.reap(0, None).unwrap_or(false) {}
  }
}

impl Drop for Iocp {
  fn drop(&mut self) {
    if self.fine_timer {
      // SAFETY: pairs `timeBeginPeriod(1)` from `init`.
      unsafe { timeEndPeriod(1) };
    }
    if self.port.is_null() {
      return;
    }
    self.drain_in_flight();
    // SAFETY: `self.port` is owned by `Iocp`.
    unsafe { CloseHandle(self.port) };
  }
}

impl IoBackend for Iocp {
  fn init(&mut self, cap: usize, _alloc: AllocHandle) -> Result<()> {
    ensure_wsa().map_err(Error::from_io_error)?;
    // SAFETY: creates a new completion port.
    let port = unsafe {
      CreateIoCompletionPort(INVALID_HANDLE_VALUE, ptr::null_mut(), 0, 1)
    };
    if port.is_null() {
      return Err(Error::from_io_error(io::Error::last_os_error()));
    }
    if let Some(mut pool) = self.pool.take() {
      pool.shutdown();
    }
    self.blocking_in_flight = 0;
    self.immediate_ready = false;
    if !self.port.is_null() {
      // SAFETY: closes previous port owned by `self`.
      unsafe { CloseHandle(self.port) };
    }
    self.port = port;
    // SAFETY: `timeBeginPeriod(1)` takes no pointers and is paired in `Drop`.
    if !self.fine_timer && unsafe { timeBeginPeriod(1) } == TIMERR_NOERROR {
      self.fine_timer = true;
    }
    self.in_flight = HashSet::with_capacity(cap);
    self.by_id.clear();
    self.by_id.resize(cap, None);
    self.entries = Vec::with_capacity(ENTRIES_MAX);
    Ok(())
  }

  #[inline]
  fn now(&self) -> Instant {
    monotonic_now()
  }

  #[inline]
  fn raw_close(&self) -> RawCloseFn {
    os_raw_close()
  }

  #[inline]
  fn capabilities(&self) -> Caps {
    Caps::NONE
  }

  fn submit(
    &mut self,
    batch: &[Submission<'_>],
    done: &mut Completions<'_>,
  ) -> Result<()> {
    let mut abort_soft_chain = false;
    for sub in batch {
      if abort_soft_chain {
        self.immediate_ready = true;
        done
          .push(Cqe::err(sub.id, from_os_code(ERROR_OPERATION_ABORTED as i32)));
        if sub.link == Link::None {
          abort_soft_chain = false;
        }
        continue;
      }
      let outcome = self.submit_one(sub, done);
      if sub.link == Link::Soft && outcome == Some(false) {
        abort_soft_chain = true;
      }
    }
    Ok(())
  }

  fn wait(
    &mut self,
    timeout: Option<Duration>,
    done: &mut Completions<'_>,
  ) -> Result<()> {
    let had_immediate = mem::replace(&mut self.immediate_ready, false);
    if had_immediate {
      if !self.in_flight.is_empty() || self.blocking_in_flight != 0 {
        let _ = self.reap(0, Some(done)).map_err(Error::from_io_error)?;
      }
      return Ok(());
    }
    let Some(timeout) = timeout else {
      if !self.in_flight.is_empty() || self.blocking_in_flight != 0 {
        let _ =
          self.reap(u32::MAX, Some(done)).map_err(Error::from_io_error)?;
      }
      return Ok(());
    };
    let deadline = StdInstant::now() + timeout;
    loop {
      let rem = deadline.saturating_duration_since(StdInstant::now());
      let ms = rem.as_nanos().div_ceil(1_000_000).min(u32::MAX as u128 - 1);
      if self.reap(ms as u32, Some(done)).map_err(Error::from_io_error)?
        || rem.is_zero()
      {
        return Ok(());
      }
    }
  }

  fn cancel(&mut self, id: OpId, _done: &mut Completions<'_>) {
    let Some(Some(ptr_val)) = self.by_id.get(id.0 as usize).copied() else {
      return;
    };
    let state = ptr_val as *mut Overlapped;
    // SAFETY: `ptr_val` is live in `self.in_flight` while present in `by_id`.
    unsafe {
      (*state).cancelled = true;
      CancelIoEx((*state).socket as HANDLE, &(*state).ov);
    }
  }
}

fn submit_socket(domain: SockDomain, ty: SockType, proto: SockProto) -> isize {
  match socket_to_raw(domain, ty, proto) {
    Ok((d, t, p)) => {
      // SAFETY: plain socket creation with no pointers.
      let socket = unsafe {
        ws::WSASocketW(
          d,
          t,
          p,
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
    Err(err) => -(err.raw_os_error().unwrap_or(ws::WSAEINVAL) as isize),
  }
}

fn submit_bind(fd: OpTarget, addr: NetAddr) -> isize {
  let Ok(handle) = target_handle(fd) else {
    return neg(ERROR_NOT_SUPPORTED);
  };
  match net_addr_to_storage(addr) {
    Ok((storage, len)) => {
      // SAFETY: `storage` holds a valid socket address of `len` bytes.
      let rc = unsafe {
        ws::bind(handle as ws::SOCKET, (&storage as *const Storage).cast(), len)
      };
      if rc == 0 { 0 } else { last_wsa_error() }
    }
    Err(err) => -(err.raw_os_error().unwrap_or(ws::WSAEINVAL) as isize),
  }
}

fn check_handle(handle: HANDLE) -> core::result::Result<(), isize> {
  // SAFETY: `GetFileType` accepts any handle value.
  if unsafe { GetFileType(handle) } == FILE_TYPE_UNKNOWN {
    // SAFETY: reads calling thread's Win32 error.
    let code = unsafe { GetLastError() };
    if code != NO_ERROR {
      return Err(neg(code));
    }
  }
  Ok(())
}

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

fn wsa_bufs(bufs: impl Iterator<Item = (*mut u8, usize)>) -> Vec<ws::WSABUF> {
  bufs
    .map(|(ptr, len)| ws::WSABUF {
      len: len.min(u32::MAX as usize) as u32,
      buf: ptr,
    })
    .collect()
}

fn local_addr(
  socket: ws::SOCKET,
) -> core::result::Result<(Storage, SockLen), isize> {
  // SAFETY: `Storage` is plain old data.
  let mut storage: Storage = unsafe { mem::zeroed() };
  let mut len = mem::size_of::<Storage>() as i32;
  // SAFETY: `storage` and `len` are valid output storage.
  let rc = unsafe {
    ws::getsockname(socket, (&mut storage as *mut Storage).cast(), &mut len)
  };
  if rc == 0 { Ok((storage, len)) } else { Err(last_wsa_error()) }
}

fn peer_addr(
  socket: ws::SOCKET,
) -> core::result::Result<(Storage, SockLen), isize> {
  // SAFETY: `Storage` is plain old data.
  let mut storage: Storage = unsafe { mem::zeroed() };
  let mut len = mem::size_of::<Storage>() as i32;
  // SAFETY: `storage` and `len` are valid output storage.
  let rc = unsafe {
    ws::getpeername(socket, (&mut storage as *mut Storage).cast(), &mut len)
  };
  if rc == 0 { Ok((storage, len)) } else { Err(last_wsa_error()) }
}

fn ensure_bound(
  socket: ws::SOCKET,
  family: u16,
) -> core::result::Result<(), isize> {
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

fn run_blocking(req: BlockingReq) -> isize {
  match req {
    BlockingReq::Read { handle, bufs, offset } => {
      file_transfer(handle, &bufs, offset, false)
    }
    BlockingReq::Write { handle, bufs, offset } => {
      file_transfer(handle, &bufs, offset, true)
    }
    BlockingReq::Fsync { handle } => {
      // SAFETY: `FlushFileBuffers` takes only the handle value.
      let ok = unsafe { FlushFileBuffers(handle) };
      if ok == FALSE { last_error() } else { 0 }
    }
    BlockingReq::Ftruncate { handle, len } => ftruncate(handle, len),
    BlockingReq::SetTimes { target, accessed, modified } => {
      set_times(&target, accessed, modified).map_or_else(io_error, |()| 0)
    }
    BlockingReq::OpenAt { dir, path, flags } => {
      open_at(dir, &path, flags).unwrap_or_else(io_error)
    }
    BlockingReq::Stat { target, out } => match stat(&target) {
      Ok(st) => {
        // SAFETY: `out` points to live operation-owned `FileStat` storage.
        unsafe { *out = st };
        0
      }
      Err(err) => io_error(err),
    },
    other => run_blocking_path(other),
  }
}

fn run_blocking_path(req: BlockingReq) -> isize {
  match req {
    BlockingReq::ReadDir { dir, buf } => {
      // SAFETY: `buf` points to live operation-owned `ReadDirBuf` storage.
      let buf_mut = unsafe { &mut *buf };
      // SAFETY: `read_dir` maintains the `opaque`/`opaque_drop` pairing.
      let (opaque, opaque_drop, raw, entries) = unsafe { buf_mut.parts_mut() };
      match read_dir(dir, raw, entries, opaque, opaque_drop) {
        Ok(res) => {
          buf_mut.result = res;
          res.entries as isize
        }
        Err(err) => io_error(err),
      }
    }
    BlockingReq::UnlinkAt { dir, path, kind } => resolve(dir, &path)
      .and_then(|p| match kind {
        UnlinkKind::File => fs::remove_file(p),
        UnlinkKind::Directory => fs::remove_dir(p),
      })
      .map_or_else(io_error, |()| 0),
    BlockingReq::RenameAt { old_dir, old_path, new_dir, new_path } => {
      resolve(old_dir, &old_path)
        .and_then(|old| fs::rename(old, resolve(new_dir, &new_path)?))
        .map_or_else(io_error, |()| 0)
    }
    BlockingReq::MkdirAt { dir, path } => {
      resolve(dir, &path).and_then(fs::create_dir).map_or_else(io_error, |()| 0)
    }
    BlockingReq::LinkAt {
      kind,
      source_dir,
      source_path,
      new_dir,
      new_path,
    } => link_at(kind, source_dir, &source_path, new_dir, &new_path)
      .map_or_else(io_error, |()| 0),
    BlockingReq::ReadlinkAt { dir, path, ptr, len } => resolve(dir, &path)
      .and_then(fs::read_link)
      .map_or_else(io_error, |target| {
        let bytes = target.as_os_str().as_encoded_bytes();
        let n = bytes.len().min(len);
        // SAFETY: `ptr` points to `len` writable operation-owned bytes.
        unsafe { ptr::copy_nonoverlapping(bytes.as_ptr(), ptr, n) };
        n as isize
      }),
    BlockingReq::GetCwd { ptr, len } => run_getcwd(ptr, len),
    BlockingReq::Spawn { program, args, env } => {
      spawn(&program, &args, env.as_deref()).unwrap_or_else(io_error)
    }
    _ => neg(ERROR_NOT_SUPPORTED),
  }
}

fn run_getcwd(ptr: *mut u8, len: usize) -> isize {
  match std::env::current_dir() {
    Ok(cwd) => {
      let bytes = cwd.as_os_str().as_encoded_bytes();
      if bytes.len() > len {
        neg(ERROR_INSUFFICIENT_BUFFER)
      } else {
        // SAFETY: `ptr` points to `len >= bytes.len()` writable bytes.
        unsafe { ptr::copy_nonoverlapping(bytes.as_ptr(), ptr, bytes.len()) };
        bytes.len() as isize
      }
    }
    Err(err) => io_error(err),
  }
}

fn file_transfer(
  handle: HANDLE,
  bufs: &[(*mut u8, usize)],
  offset: Option<u64>,
  write: bool,
) -> isize {
  let mut total = 0usize;
  for &(ptr, raw_len) in bufs {
    let at = offset.map(|o| o + total as u64);
    let len = raw_len.min(u32::MAX as usize) as u32;
    match transfer_once(handle, ptr, len, at, write) {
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
) -> core::result::Result<u32, isize> {
  // SAFETY: `OVERLAPPED` is plain old data.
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
  // SAFETY: `ptr` is valid for `len` bytes until `BlockingDone` is posted.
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
  // SAFETY: reads calling thread's Win32 error.
  match unsafe { GetLastError() } {
    ERROR_IO_PENDING if !ov_ptr.is_null() => {
      // SAFETY: waits for `ov` started above.
      let ok = unsafe { GetOverlappedResult(handle, ov_ptr, &mut n, TRUE) };
      if ok != FALSE {
        Ok(n)
      } else {
        // SAFETY: reads calling thread's Win32 error.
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

fn ftruncate(handle: HANDLE, len: u64) -> isize {
  let Ok(end) = i64::try_from(len) else {
    return neg(ERROR_INVALID_PARAMETER);
  };
  let info = FILE_END_OF_FILE_INFO { EndOfFile: end };
  // SAFETY: `info` matches `FileEndOfFileInfo` layout.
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

fn final_path(handle: HANDLE) -> io::Result<PathBuf> {
  let mut buf = vec![0u16; 512];
  loop {
    // SAFETY: `buf` holds `buf.len()` writable `u16` elements.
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

fn os_str(s: &CStr) -> io::Result<&OsStr> {
  s.to_str().map(OsStr::new).map_err(|_| {
    io::Error::from_raw_os_error(ERROR_NO_UNICODE_TRANSLATION as i32)
  })
}

fn resolve(dir: HANDLE, path: &CStr) -> io::Result<PathBuf> {
  let p = Path::new(os_str(path)?);
  if p.has_root() || dir == WINDOWS_CWD {
    return Ok(p.to_path_buf());
  }
  Ok(final_path(dir)?.join(p))
}

fn open_at(dir: HANDLE, path: &CStr, flags: OpenFlags) -> io::Result<isize> {
  if !flags.reads() && !flags.writes() {
    return Err(io::Error::from_raw_os_error(ERROR_INVALID_PARAMETER as i32));
  }
  if flags.contains(OpenFlags::NOFOLLOW) {
    return Err(io::Error::from_raw_os_error(ERROR_NOT_SUPPORTED as i32));
  }
  let resolved = resolve(dir, path)?;
  let mut options = OpenOptions::new();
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
  let file = options.open(resolved)?;
  if flags.contains(OpenFlags::DIRECTORY) && !file.metadata()?.is_dir() {
    return Err(io::Error::from_raw_os_error(ERROR_DIRECTORY as i32));
  }
  Ok(file.into_raw_handle() as isize)
}

fn stat(target: &BlockingPath) -> io::Result<FileStat> {
  match target {
    BlockingPath::Fd(h) => stat_handle(*h),
    BlockingPath::Path { dir, path, follow_symlinks } => {
      let mut flags = FILE_FLAG_BACKUP_SEMANTICS;
      if !follow_symlinks {
        flags |= FILE_FLAG_OPEN_REPARSE_POINT;
      }
      let file = OpenOptions::new()
        .access_mode(0)
        .custom_flags(flags)
        .open(resolve(*dir, path)?)?;
      stat_handle(file.as_raw_handle())
    }
  }
}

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
  target: &BlockingPath,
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
    // SAFETY: `atime_ptr` and `mtime_ptr` are null or valid `FILETIME` pointers.
    let ok = unsafe { SetFileTime(handle, ptr::null(), atime_ptr, mtime_ptr) };
    if ok == FALSE { Err(io::Error::last_os_error()) } else { Ok(()) }
  };
  match target {
    BlockingPath::Fd(h) => apply(*h),
    BlockingPath::Path { dir, path, follow_symlinks } => {
      let mut flags = FILE_FLAG_BACKUP_SEMANTICS;
      if !follow_symlinks {
        flags |= FILE_FLAG_OPEN_REPARSE_POINT;
      }
      let file = OpenOptions::new()
        .access_mode(FILE_WRITE_ATTRIBUTES)
        .custom_flags(flags)
        .open(resolve(*dir, path)?)?;
      apply(file.as_raw_handle())
    }
  }
}

fn stat_handle(handle: HANDLE) -> io::Result<FileStat> {
  // SAFETY: `ManuallyDrop` borrows `handle` without closing it.
  let file = ManuallyDrop::new(unsafe { File::from_raw_handle(handle) });
  let metadata = file.metadata()?;
  // SAFETY: `BY_HANDLE_FILE_INFORMATION` is plain old data.
  let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { mem::zeroed() };
  // SAFETY: `info` is valid output storage.
  let has_info =
    unsafe { GetFileInformationByHandle(handle, &mut info) } != FALSE;
  let (nlink, dev, ino, mut accessed, mut modified) = if has_info {
    (
      u64::from(info.nNumberOfLinks),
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
  // SAFETY: `FILE_BASIC_INFO` is plain old data.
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
  let ft = metadata.file_type();
  let (file_type, type_bits) = if ft.is_symlink() {
    (FileType::Symlink, 0o120000)
  } else if ft.is_dir() {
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

struct DirState {
  iter: fs::ReadDir,
  pending: Option<(OsString, Option<FileType>)>,
}

unsafe fn drop_dir_state(state: *mut ()) {
  // SAFETY: `state` came from `Box::into_raw(Box::<DirState>::new(..))`.
  drop(unsafe { Box::from_raw(state.cast::<DirState>()) });
}

fn read_dir(
  dir: HANDLE,
  raw: &mut [u8],
  out: &mut [DirEntryRef],
  opaque: &mut *mut (),
  opaque_drop: &mut Option<OpaqueDropFn>,
) -> io::Result<ReadDirResult> {
  if opaque.is_null() {
    let iter = fs::read_dir(final_path(dir)?)?;
    *opaque = Box::into_raw(Box::new(DirState { iter, pending: None })).cast();
    // SAFETY: `drop_dir_state` frees `DirState` once on drop.
    *opaque_drop = Some(unsafe { OpaqueDropFn::new(drop_dir_state) });
  }
  // SAFETY: `opaque` points to a live `DirState`.
  let state = unsafe { &mut *opaque.cast::<DirState>() };
  let mut written = 0;
  let mut raw_written = 0;
  let mut eof = false;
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
          let ft = entry.file_type().ok().map(|ty| {
            if ty.is_symlink() {
              FileType::Symlink
            } else if ty.is_dir() {
              FileType::Directory
            } else {
              FileType::File
            }
          });
          (entry.file_name(), ft)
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
    // SAFETY: `opaque` holds the live `DirState` allocated above.
    unsafe { drop_dir_state(*opaque) };
    *opaque = ptr::null_mut();
    *opaque_drop = None;
  }
  Ok(ReadDirResult { entries: written, raw_written, eof })
}

fn link_at(
  kind: LinkKind,
  source_dir: HANDLE,
  source: &CStr,
  new_dir: HANDLE,
  new: &CStr,
) -> io::Result<()> {
  let new_path = resolve(new_dir, new)?;
  match kind {
    LinkKind::Hard => fs::hard_link(resolve(source_dir, source)?, new_path),
    LinkKind::Soft => {
      let src = os_str(source)?;
      let target = new_path.parent().unwrap_or(Path::new("")).join(src);
      if target.is_dir() {
        std::os::windows::fs::symlink_dir(src, new_path)
      } else {
        std::os::windows::fs::symlink_file(src, new_path)
      }
    }
  }
}

fn spawn(
  program: &CStr,
  args: &[CString],
  env: Option<&[CString]>,
) -> io::Result<isize> {
  let mut command = std::process::Command::new(os_str(program)?);
  for arg in args.iter().skip(1) {
    command.arg(os_str(arg)?);
  }
  if let Some(vars) = env {
    command.env_clear();
    for var in vars {
      let var_os = os_str(var)?;
      let bytes = var_os.as_encoded_bytes();
      let split = bytes.iter().position(|&b| b == b'=').unwrap_or(bytes.len());
      // SAFETY: splitting at ASCII `'='` preserves valid OsStr encoding.
      let (key, val) = unsafe {
        (
          OsStr::from_encoded_bytes_unchecked(&bytes[..split]),
          OsStr::from_encoded_bytes_unchecked(
            bytes.get(split + 1..).unwrap_or_default(),
          ),
        )
      };
      command.env(key, val);
    }
  }
  Ok(command.spawn()?.id() as isize)
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::backend::Checked;

  #[test]
  #[cfg_attr(miri, ignore = "needs a real backend")]
  fn refused_post_retries_and_reports_blocking_job() {
    let mut io = Checked::new(Iocp::new());
    io.init(8, crate::alloc::global()).unwrap();
    io.inner().refuse_blocking_posts.store(1, Ordering::SeqCst);

    let mut cwd = vec![0u8; 4096];
    let mut out = alloc_crate::vec::Vec::new_in(crate::alloc::global());
    io.submit(
      &[Submission::new(
        OpId(1),
        SysOp::GetCwd { buf: BufSliceMut::from_slice(&mut cwd) },
      )],
      &mut Completions::new(&mut out),
    )
    .unwrap();

    io.wait(Some(Duration::from_secs(5)), &mut Completions::new(&mut out))
      .unwrap();
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].id, OpId(1));
    assert!(out[0].result.unwrap() > 0);
    assert_eq!(io.inner().blocking_in_flight, 0);
    assert_eq!(io.inner().refuse_blocking_posts.load(Ordering::SeqCst), 0);
  }
}
