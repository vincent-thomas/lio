//! Filesystem resource types.

use std::{
  ffi::{CString, OsStr, OsString},
  io,
  path::{Path, PathBuf},
  ptr::NonNull,
};

use crate::alloc::AllocHandle;
use crate::api::{
  FileMode, FileTimeUpdate, FileType, OpenFlags, ReadDirBuf, UnlinkKind,
  io::Io,
  ops,
  resource::{Descriptor, DirectResource, FromResource, Resource},
};
use crate::backend::op::Op;
use crate::model::{Cx, OpModel, Step, Ticket};
use crate::ready;
use crate::{BufResult, Initialized, IoBuf, IoBufMutVec, IoSlicesMut};

const DEFAULT_READ_DIR_SCRATCH_BYTES: usize = 4096;
const DEFAULT_READ_DIR_ENTRIES_CAP: usize = 32;
const DEFAULT_READ_LINK_BYTES: usize = 256;
const DEFAULT_READ_TO_STRING_BYTES: usize = 64 * 1024;
const DEFAULT_REMOVE_DIR_ALL_SCRATCH_BYTES: usize = 4096;
const DEFAULT_REMOVE_DIR_ALL_ENTRIES_CAP: usize = 32;
/// `rw-rw-rw-`, less the umask: what `std::fs::OpenOptions` creates files
/// with.
const DEFAULT_FILE_MODE: FileMode = match FileMode::from_octal(0o666) {
  Some(mode) => mode,
  None => panic!("0o666 is a valid file mode"),
};

/// A regular file resource opened through lio.
pub struct File(Resource);

resource_newtype!(File(Resource));

impl File {
  /// Reads from a fixed offset into the provided buffer.
  ///
  /// An `offset` above `i64::MAX` completes with
  /// [`InvalidInput`](io::ErrorKind::InvalidInput); see [`crate::api::read_at`].
  pub fn read_at(&self, buf: Vec<u8>, offset: u64) -> Io<ops::Read<Vec<u8>>> {
    crate::api::read_at(self, buf, offset)
  }

  /// Writes the provided buffer at a fixed offset.
  ///
  /// An `offset` above `i64::MAX` completes with
  /// [`InvalidInput`](io::ErrorKind::InvalidInput); see [`crate::api::write_at`].
  pub fn write_at(&self, buf: Vec<u8>, offset: u64) -> Io<ops::Write<Vec<u8>>> {
    crate::api::write_at(self, buf, offset)
  }

  /// Synchronizes file contents and metadata to stable storage.
  pub fn sync_all(&self) -> Io<ops::Fsync> {
    crate::api::fsync(self)
  }

  /// Synchronizes file data to stable storage without necessarily flushing
  /// non-essential metadata.
  pub fn sync_data(&self) -> Io<ops::Fsync> {
    crate::api::fdatasync(self)
  }

  /// Truncates or extends this file to `len` bytes.
  ///
  /// A `len` above `i64::MAX` completes with
  /// [`InvalidInput`](io::ErrorKind::InvalidInput); see [`crate::api::ftruncate`].
  pub fn set_len(&self, len: u64) -> Io<ops::Ftruncate> {
    crate::api::ftruncate(self, len)
  }

  /// Updates the access and modification timestamps of this open file.
  pub fn set_times(
    &self,
    accessed: FileTimeUpdate,
    modified: FileTimeUpdate,
  ) -> Io<ops::SetTimes> {
    crate::api::futimens(self, accessed, modified)
  }

  /// Reads metadata for this open file.
  pub fn metadata(&self) -> Io<ops::Stat> {
    crate::api::fstat(self)
  }
}

/// An opened directory handle.
pub struct Directory(Resource);

resource_newtype!(Directory(Resource));

impl Directory {
  /// Opens a directory relative to the current working directory.
  pub fn open(path: std::ffi::CString) -> Io<OpenDirectory> {
    Io::from_op(OpenDirectory { inner: open_dir(Resource::cwd(), path) })
  }

  /// Reads one batch of entries from the directory.
  pub fn readdir(&self, buf: ReadDirBuf) -> Io<ops::ReadDir> {
    crate::api::readdir(self, buf)
  }

  /// Synchronizes directory metadata to stable storage.
  pub fn sync_all(&self) -> Io<ops::Fsync> {
    crate::api::fsync(self)
  }
}

/// One directory entry yielded by [`ReadDir`].
#[derive(Debug, Clone)]
pub struct DirEntry {
  parent: PathBuf,
  file_name: OsString,
  file_type: Option<FileType>,
  ino: Option<u64>,
}

impl DirEntry {
  fn from_view(parent: PathBuf, view: crate::api::DirEntryView<'_>) -> Self {
    Self {
      parent,
      file_name: ops::os_string_from_bytes(view.name),
      file_type: view.file_type,
      ino: view.ino,
    }
  }

  pub fn file_name(&self) -> &OsStr {
    &self.file_name
  }

  pub fn path(&self) -> PathBuf {
    self.parent.join(&self.file_name)
  }

  pub fn file_type(&self) -> Option<FileType> {
    self.file_type
  }

  pub fn ino(&self) -> Option<u64> {
    self.ino
  }
}

/// High-level directory reader mirroring the standard-library shape.
#[derive(Debug)]
pub struct ReadDir {
  entries: std::vec::IntoIter<io::Result<DirEntry>>,
}

impl ReadDir {
  fn new(entries: Vec<io::Result<DirEntry>>) -> Self {
    Self { entries: entries.into_iter() }
  }
}

impl Iterator for ReadDir {
  type Item = io::Result<DirEntry>;

  fn next(&mut self) -> Option<Self::Item> {
    self.entries.next()
  }
}

/// Builder-style options for opening files.
#[derive(Debug, Clone)]
pub struct OpenOptions {
  read: bool,
  write: bool,
  append: bool,
  truncate: bool,
  create: bool,
  create_new: bool,
  mode: FileMode,
}

impl Default for OpenOptions {
  fn default() -> Self {
    Self::new()
  }
}

impl OpenOptions {
  /// Creates a fresh set of open options.
  pub const fn new() -> Self {
    Self {
      read: false,
      write: false,
      append: false,
      truncate: false,
      create: false,
      create_new: false,
      mode: DEFAULT_FILE_MODE,
    }
  }

  /// Sets read access.
  pub const fn read(mut self, read: bool) -> Self {
    self.read = read;
    self
  }

  /// Sets write access.
  pub const fn write(mut self, write: bool) -> Self {
    self.write = write;
    self
  }

  /// Sets append mode.
  pub const fn append(mut self, append: bool) -> Self {
    self.append = append;
    self
  }

  /// Sets truncate mode.
  pub const fn truncate(mut self, truncate: bool) -> Self {
    self.truncate = truncate;
    self
  }

  /// Sets create mode.
  pub const fn create(mut self, create: bool) -> Self {
    self.create = create;
    self
  }

  /// Sets create-new mode.
  pub const fn create_new(mut self, create_new: bool) -> Self {
    self.create_new = create_new;
    self
  }

  /// Sets the mode used when creating a file.
  pub const fn mode(mut self, mode: FileMode) -> Self {
    self.mode = mode;
    self
  }

  /// Opens a file relative to the current working directory.
  ///
  /// As with [`std::fs::OpenOptions`], `truncate`, `create` and `create_new`
  /// need write access, and `truncate` with `append` needs `create_new`;
  /// otherwise the open fails with [`io::ErrorKind::InvalidInput`] and
  /// touches nothing.
  pub fn open(self, path: std::ffi::CString) -> Io<OpenFile> {
    Io::from_op(OpenFile {
      state: match self.flags() {
        Ok(flags) => OpenFileState::Opening(ops::OpenAt::new(
          Resource::cwd(),
          path,
          flags,
          self.mode,
        )),
        Err(msg) => OpenFileState::Invalid(msg, ops::Nop::new()),
      },
    })
  }

  fn flags(&self) -> Result<OpenFlags, &'static str> {
    // Without write access the backend would still truncate (or create) the
    // file on some platforms, and refuse on others.
    if self.append {
      if self.truncate && !self.create_new {
        return Err("truncating a file opened for appending needs create_new");
      }
    } else if !self.write && (self.truncate || self.create || self.create_new) {
      return Err("truncating or creating a file needs write access");
    }
    let mut flags = OpenFlags::empty();
    // With neither read nor write requested, open read-only.
    if self.read || !(self.write || self.append) {
      flags |= OpenFlags::READ;
    }
    if self.write {
      flags |= OpenFlags::WRITE;
    }
    if self.append {
      flags |= OpenFlags::APPEND;
    }
    if self.truncate {
      flags |= OpenFlags::TRUNCATE;
    }
    if self.create_new {
      flags |= OpenFlags::CREATE | OpenFlags::EXCLUSIVE;
    } else if self.create {
      flags |= OpenFlags::CREATE;
    }
    Ok(flags)
  }
}

/// Opens a directory for reading.
fn open_dir(parent: Resource, name: CString) -> ops::OpenAt {
  ops::OpenAt::new(
    parent,
    name,
    OpenFlags::READ | OpenFlags::DIRECTORY,
    FileMode::empty(),
  )
}

/// Open-file operation specialized to return a typed [`File`].
pub struct OpenFile {
  state: OpenFileState,
}

enum OpenFileState {
  Opening(ops::OpenAt),
  /// The options were invalid: completes with this `InvalidInput` message,
  /// from the driver like any other result.
  Invalid(&'static str, ops::Nop),
}

impl OpModel for OpenFile {
  type Item = io::Result<File>;

  fn poll(&mut self, cx: &mut Cx<'_>) -> Step<Self::Item> {
    match &mut self.state {
      OpenFileState::Opening(open) => {
        Step::Done(ready!(open.poll(cx)).map(File::from_resource))
      }
      OpenFileState::Invalid(msg, nop) => {
        let _ = ready!(nop.poll(cx));
        Step::Done(Err(io::Error::new(io::ErrorKind::InvalidInput, *msg)))
      }
    }
  }
}

/// Open-directory operation specialized to return a typed [`Directory`].
pub struct OpenDirectory {
  inner: ops::OpenAt,
}

impl OpModel for OpenDirectory {
  type Item = io::Result<Directory>;

  fn poll(&mut self, cx: &mut Cx<'_>) -> Step<Self::Item> {
    Step::Done(ready!(self.inner.poll(cx)).map(Directory::from_resource))
  }
}

/// Open-directory operation specialized to return a high-level [`ReadDir`].
pub struct OpenReadDir {
  state: OpenReadDirState,
  parent: PathBuf,
  entries: Vec<io::Result<DirEntry>>,
}

enum OpenReadDirState {
  /// The path could not be represented; completes with `InvalidInput`.
  InvalidPath(ops::Nop),
  Opening(ops::OpenAt),
  Reading {
    fd: Resource,
    read: ops::ReadDir,
  },
}

impl OpModel for OpenReadDir {
  type Item = io::Result<ReadDir>;

  fn poll(&mut self, cx: &mut Cx<'_>) -> Step<Self::Item> {
    // Bounded by the directory: every pass past the first reads at least one
    // entry (zero before EOF panics below) or returns.
    loop {
      let (fd, buf) = match &mut self.state {
        OpenReadDirState::InvalidPath(nop) => {
          let _ = ready!(nop.poll(cx));
          return Step::Done(Err(ops::nul_path_error()));
        }
        OpenReadDirState::Opening(open) => match ready!(open.poll(cx)) {
          Ok(fd) => {
            let buf = ReadDirBuf::with_capacity(
              DEFAULT_READ_DIR_SCRATCH_BYTES,
              DEFAULT_READ_DIR_ENTRIES_CAP,
            );
            (fd, buf)
          }
          Err(err) => return Step::Done(Err(err)),
        },
        OpenReadDirState::Reading { fd, read } => {
          let buf = match ready!(read.poll(cx)) {
            Ok(buf) => buf,
            Err(err) => return Step::Done(Err(err)),
          };
          let eof = buf.result.eof;
          if !eof && buf.result.entries == 0 {
            panic!(
              "lio::fs::read_dir made no progress: low-level readdir returned zero entries before EOF; internal buffer is too small"
            );
          }
          self.entries.extend(
            buf
              .iter()
              .map(|entry| Ok(DirEntry::from_view(self.parent.clone(), entry))),
          );
          if eof {
            let entries = std::mem::take(&mut self.entries);
            return Step::Done(Ok(ReadDir::new(entries)));
          }
          (fd.clone(), buf)
        }
      };
      self.state = OpenReadDirState::Reading {
        read: ops::ReadDir::new(fd.clone(), buf),
        fd,
      };
    }
  }
}

struct PendingDirEntry {
  name: CString,
  file_type: Option<FileType>,
}

struct RemoveDirFrame {
  parent: Resource,
  name: CString,
  fd: Resource,
  buf: Option<ReadDirBuf>,
  entries: Vec<PendingDirEntry, AllocHandle>,
  /// Subdirectories found so far, removed one after another once the
  /// entries read with them are gone.
  dirs: Vec<CString, AllocHandle>,
  eof: bool,
}

impl RemoveDirFrame {
  fn new_in(
    parent: Resource,
    name: CString,
    fd: Resource,
    alloc: AllocHandle,
  ) -> Self {
    Self {
      parent,
      name,
      fd,
      buf: Some(ReadDirBuf::with_capacity(
        DEFAULT_REMOVE_DIR_ALL_SCRATCH_BYTES,
        DEFAULT_REMOVE_DIR_ALL_ENTRIES_CAP,
      )),
      entries: Vec::new_in(alloc.clone()),
      dirs: Vec::new_in(alloc),
      eof: false,
    }
  }

  fn next_read(&mut self) -> ops::ReadDir {
    let Some(buf) = self.buf.take() else {
      unreachable!("remove_dir_all buffer missing");
    };
    ops::ReadDir::new(self.fd.clone(), buf)
  }

  fn push_entries(&mut self, buf: ReadDirBuf) {
    self.entries.extend(buf.iter().map(|entry| {
      let Ok(name) = CString::new(entry.name) else {
        unreachable!("directory entry names never contain NUL bytes");
      };
      PendingDirEntry { name, file_type: entry.file_type }
    }));
    self.buf = Some(buf);
  }
}

/// How many entries of one directory are removed at the same time.
const REMOVE_DIR_ALL_CONCURRENCY: usize = 16;

/// Recursive directory-removal operation specialized to return `()`.
///
/// The files of a directory are removed concurrently, up to
/// `REMOVE_DIR_ALL_CONCURRENCY` at a time. Its subdirectories are removed
/// one after another, so the number of open directories stays the depth of
/// the tree.
pub struct RemoveDirAll {
  stack: Option<Vec<RemoveDirFrame, AllocHandle>>,
  state: RemoveDirAllState,
}

enum RemoveDirAllState {
  Opening {
    parent: Resource,
    name: CString,
    open: ops::OpenAt,
  },
  Reading {
    read: ops::ReadDir,
  },
  /// Removing the entries read so far that are not directories.
  Clearing {
    in_flight: Vec<Clearing, AllocHandle>,
  },
  /// Removing a directory that has been emptied.
  Removing {
    unlink: ops::UnlinkAt,
  },
}

/// One entry of the directory being cleared.
enum Clearing {
  /// An entry whose type the directory listing did not say.
  Stat {
    name: CString,
    stat: ops::Stat,
  },
  Unlink(ops::UnlinkAt),
}

impl RemoveDirAllState {
  fn opening(parent: Resource, name: CString) -> Self {
    Self::Opening { open: open_dir(parent.clone(), name.clone()), parent, name }
  }
}

impl RemoveDirAll {
  fn new(path: CString) -> Self {
    Self {
      stack: None,
      state: RemoveDirAllState::opening(Resource::cwd(), path),
    }
  }

  fn stack_mut(
    &mut self,
    alloc: AllocHandle,
  ) -> &mut Vec<RemoveDirFrame, AllocHandle> {
    self.stack.get_or_insert_with(|| Vec::new_in(alloc))
  }

  /// The next step for the directory on top of the stack, or `None` when
  /// every directory has been removed.
  fn next_state(&mut self, alloc: AllocHandle) -> Option<RemoveDirAllState> {
    let stack = self.stack.as_mut()?;
    let frame = stack.last_mut()?;

    if !frame.entries.is_empty() {
      return Some(RemoveDirAllState::Clearing {
        in_flight: Vec::new_in(alloc),
      });
    }
    if let Some(name) = frame.dirs.pop() {
      return Some(RemoveDirAllState::opening(frame.fd.clone(), name));
    }
    if !frame.eof {
      return Some(RemoveDirAllState::Reading { read: frame.next_read() });
    }

    let frame = stack.pop()?;
    Some(RemoveDirAllState::Removing {
      unlink: ops::UnlinkAt::new(
        frame.parent,
        frame.name,
        UnlinkKind::Directory,
      ),
    })
  }
}

impl RemoveDirFrame {
  /// Starts removing entries until `in_flight` is full or none are left.
  /// Directories are set aside.
  fn start_clearing(
    &mut self,
    in_flight: &mut Vec<Clearing, AllocHandle>,
  ) -> bool {
    let mut started = false;
    while in_flight.len() < REMOVE_DIR_ALL_CONCURRENCY
      && let Some(entry) = self.entries.pop()
    {
      match entry.file_type {
        Some(FileType::Directory) => self.dirs.push(entry.name),
        Some(_) => {
          in_flight.push(Clearing::Unlink(self.unlink_file(entry.name)));
          started = true;
        }
        None => {
          in_flight.push(Clearing::Stat {
            stat: ops::Stat::new(ops::StatOf::Path {
              dir: self.fd.clone(),
              path: entry.name.clone(),
              follow_symlinks: false,
            }),
            name: entry.name,
          });
          started = true;
        }
      }
    }
    started
  }

  fn unlink_file(&self, name: CString) -> ops::UnlinkAt {
    ops::UnlinkAt::new(self.fd.clone(), name, UnlinkKind::File)
  }

  /// Polls every entry being cleared. Returns whether any of them moved on,
  /// or the first error.
  fn poll_clearing(
    &mut self,
    in_flight: &mut Vec<Clearing, AllocHandle>,
    cx: &mut Cx<'_>,
  ) -> io::Result<bool> {
    let mut progressed = false;
    let mut i = 0;
    while let Some(entry) = in_flight.get_mut(i) {
      match entry {
        Clearing::Stat { name, stat } => {
          let Step::Done(stat) = stat.poll(cx) else {
            i += 1;
            continue;
          };
          let name = std::mem::take(name);
          if stat?.is_dir() {
            self.dirs.push(name);
            in_flight.swap_remove(i);
          } else {
            // Polled, and so submitted, on the next round.
            *entry = Clearing::Unlink(self.unlink_file(name));
            i += 1;
          }
          progressed = true;
        }
        Clearing::Unlink(unlink) => {
          let Step::Done(done) = unlink.poll(cx) else {
            i += 1;
            continue;
          };
          done?;
          in_flight.swap_remove(i);
          progressed = true;
        }
      }
    }
    Ok(progressed)
  }
}

impl OpModel for RemoveDirAll {
  type Item = io::Result<()>;

  fn poll(&mut self, cx: &mut Cx<'_>) -> Step<Self::Item> {
    // Bounded by the tree: every pass finishes an operation (open, read,
    // clear or remove), each of which the tree's entries bound, or returns.
    loop {
      let next = match &mut self.state {
        RemoveDirAllState::Opening { parent, name, open } => {
          let fd = match ready!(open.poll(cx)) {
            Ok(fd) => fd,
            Err(err) => return Step::Done(Err(err)),
          };
          let alloc = cx.lio().alloc_handle();
          let mut frame = RemoveDirFrame::new_in(
            parent.clone(),
            name.clone(),
            fd,
            alloc.clone(),
          );
          let read = frame.next_read();
          self.stack_mut(alloc).push(frame);
          Some(RemoveDirAllState::Reading { read })
        }
        RemoveDirAllState::Reading { read } => {
          let buf = match ready!(read.poll(cx)) {
            Ok(buf) => buf,
            Err(err) => return Step::Done(Err(err)),
          };
          if !buf.result.eof && buf.result.entries == 0 {
            panic!(
              "lio::fs::remove_dir_all made no progress: low-level readdir returned zero entries before EOF; internal buffer is too small"
            );
          }
          let Some(frame) = self.stack.as_mut().and_then(|s| s.last_mut())
          else {
            unreachable!("remove_dir_all missing frame for directory read");
          };
          frame.eof = buf.result.eof;
          frame.push_entries(buf);
          self.next_state(cx.lio().alloc_handle())
        }
        RemoveDirAllState::Clearing { in_flight } => {
          let Some(frame) = self.stack.as_mut().and_then(|s| s.last_mut())
          else {
            unreachable!("remove_dir_all missing frame for its entries");
          };
          // Bounded by the frame's entries: a pass that neither starts nor
          // finishes a removal returns.
          loop {
            let started = frame.start_clearing(in_flight);
            let progressed = match frame.poll_clearing(in_flight, cx) {
              Ok(progressed) => progressed,
              // Dropping the rest cancels what is still in flight.
              Err(err) => return Step::Done(Err(err)),
            };
            if in_flight.is_empty() && frame.entries.is_empty() {
              break;
            }
            if !started && !progressed {
              return Step::Pending;
            }
          }
          self.next_state(cx.lio().alloc_handle())
        }
        RemoveDirAllState::Removing { unlink } => {
          if let Err(err) = ready!(unlink.poll(cx)) {
            return Step::Done(Err(err));
          }
          self.next_state(cx.lio().alloc_handle())
        }
      };
      match next {
        Some(state) => self.state = state,
        None => return Step::Done(Ok(())),
      }
    }
  }
}

/// High-level symbolic-link target reader.
pub struct ReadLink {
  path: CString,
  state: ReadLinkState,
}

enum ReadLinkState {
  /// The path could not be represented; completes with `InvalidInput`.
  InvalidPath(ops::Nop),
  Pending(usize),
  Reading(Ticket<BufResult<usize, Vec<u8, AllocHandle>>>),
}

impl ReadLink {
  fn new(path: CString) -> Self {
    Self { path, state: ReadLinkState::Pending(DEFAULT_READ_LINK_BYTES) }
  }

  fn submit_read(
    path: &CString,
    len: usize,
    cx: &mut Cx<'_>,
  ) -> Ticket<BufResult<usize, Vec<u8, AllocHandle>>> {
    let buf = Vec::with_capacity_in(len, cx.lio().alloc_handle());
    cx.submit(
      (Some(path.clone()), Some(buf)),
      |(path, buf)| {
        let Some(buf) = buf.as_mut() else {
          unreachable!("read_link buffer missing");
        };
        let Some(path) = path.take() else {
          unreachable!("read_link path missing");
        };
        let Some(ptr) = NonNull::new(buf.as_mut_ptr()) else {
          unreachable!("read_link buffer pointer is non-null");
        };
        action_io!(Op::ReadlinkAt {
          dir_fd: Resource::cwd(),
          path,
          buf: ptr,
          buf_len: buf.capacity(),
        })
      },
      |(_, buf), done| {
        let Some(mut buf) = buf.take() else {
          unreachable!("read_link buffer missing");
        };
        let cap = buf.capacity();
        let result = done.count().inspect(|&len| {
          let len = len.min(cap);
          // SAFETY: the backend wrote `len <= cap` bytes into `buf`.
          unsafe { buf.set_len(len) };
        });
        (result, buf)
      },
    )
  }
}

impl OpModel for ReadLink {
  type Item = io::Result<PathBuf>;

  fn poll(&mut self, cx: &mut Cx<'_>) -> Step<Self::Item> {
    loop {
      match &mut self.state {
        ReadLinkState::InvalidPath(nop) => {
          let _ = ready!(nop.poll(cx));
          return Step::Done(Err(ops::nul_path_error()));
        }
        ReadLinkState::Pending(len) => {
          let ticket = Self::submit_read(&self.path, *len, cx);
          self.state = ReadLinkState::Reading(ticket);
        }
        ReadLinkState::Reading(read) => match ready!(read.poll(cx)) {
          // The target may have been cut off: try again with more room.
          (Ok(n), buf) if n == buf.capacity() => {
            let next_len = buf.capacity().saturating_mul(2).max(1);
            // Each pass doubles the room, so the target's length bounds the
            // passes; a length that stopped growing would spin forever.
            assert!(next_len > buf.capacity(), "read_link buffer cannot grow");
            self.state = ReadLinkState::Pending(next_len);
          }
          (Ok(_), buf) => {
            return Step::Done(Ok(PathBuf::from(ops::os_string_from_bytes(
              &buf,
            ))));
          }
          (Err(err), _) => return Step::Done(Err(err)),
        },
      }
    }
  }
}

/// High-level UTF-8 file reader.
///
/// Each read appends to the bytes read so far, so no byte is copied after
/// it is read. A file that does not fit the first read is sized with a
/// stat, and the rest of it is read into room made for exactly that size.
///
/// Reads give their offset, so that a backend can make one at once when the
/// data is cached. A file with no offsets, such as a pipe, is read from where
/// it is instead.
pub struct ReadToString {
  state: ReadToStringState,
  /// The stat after the first read was made.
  sized: bool,
  /// No read has failed for lack of offsets.
  seekable: bool,
}

#[allow(clippy::large_enum_variant)]
enum ReadToStringState {
  /// The path could not be represented; completes with `InvalidInput`.
  InvalidPath(ops::Nop),
  Opening(ops::OpenAt),
  Reading {
    fd: Resource,
    read: ops::Read<Tail>,
  },
  /// The first read filled its room: the file's size says how much room
  /// the rest needs.
  Sizing {
    fd: Resource,
    stat: ops::Stat,
    bytes: Vec<u8>,
  },
}

/// Room left after a read of the size a stat reported, for the read that
/// finds the end of the file.
const READ_TO_STRING_END_BYTES: usize = 32;

/// A read buffer that lends the spare capacity of a `Vec<u8>`, so that a
/// read appends to the bytes the `Vec` holds.
struct Tail(Vec<u8>);

// SAFETY: the one region is the `Vec`'s spare capacity, which stays in place
// because nothing touches the `Vec` while the read owns it. `commit` takes
// only a proof for that region, and publishes only the prefix it names.
unsafe impl IoBufMutVec for Tail {
  fn bufs_mut<'a>(&'a mut self, out: &mut IoSlicesMut<'a>) {
    out.push(self.0.spare_capacity_mut());
  }

  fn commit(&mut self, _index: usize, initialized: Initialized<'_>) {
    let len = self.0.len();
    let spare = self.0.spare_capacity_mut();
    assert!(
      initialized.as_ptr() == spare.as_mut_ptr().cast::<u8>(),
      "initialized proof does not match this buffer's spare capacity"
    );
    assert_eq!(
      initialized.region_len(),
      spare.len(),
      "initialized proof does not match this buffer's spare capacity"
    );
    // SAFETY: the proof names the spare capacity, and says its first
    // `initialized.len()` bytes, no more than that capacity, were written.
    unsafe { self.0.set_len(len + initialized.len()) }
  }
}

impl ReadToString {
  fn new(path: CString) -> Self {
    Self {
      state: ReadToStringState::Opening(ops::OpenAt::new(
        Resource::cwd(),
        path,
        OpenFlags::READ,
        FileMode::empty(),
      )),
      sized: false,
      seekable: true,
    }
  }
}

impl OpModel for ReadToString {
  type Item = io::Result<String>;

  fn poll(&mut self, cx: &mut Cx<'_>) -> Step<Self::Item> {
    // Bounded by the file: each pass finishes an operation, or returns.
    loop {
      let (fd, mut bytes) = match &mut self.state {
        ReadToStringState::InvalidPath(nop) => {
          let _ = ready!(nop.poll(cx));
          return Step::Done(Err(ops::nul_path_error()));
        }
        ReadToStringState::Opening(open) => match ready!(open.poll(cx)) {
          Ok(fd) => (fd, Vec::new()),
          Err(err) => return Step::Done(Err(err)),
        },
        ReadToStringState::Reading { fd, read } => {
          match ready!(read.poll(cx)) {
            (Ok(0), Tail(bytes)) => {
              return Step::Done(String::from_utf8(bytes).map_err(|err| {
                io::Error::new(io::ErrorKind::InvalidData, err)
              }));
            }
            (Ok(_), Tail(bytes))
              if !self.sized && bytes.len() == bytes.capacity() =>
            {
              self.sized = true;
              self.state = ReadToStringState::Sizing {
                stat: ops::Stat::new(ops::StatOf::File(fd.clone())),
                fd: fd.clone(),
                bytes,
              };
              continue;
            }
            (Ok(_), Tail(bytes)) => (fd.clone(), bytes),
            (Err(err), Tail(bytes))
              if self.seekable && err.kind() == io::ErrorKind::NotSeekable =>
            {
              self.seekable = false;
              (fd.clone(), bytes)
            }
            (Err(err), _) => return Step::Done(Err(err)),
          }
        }
        ReadToStringState::Sizing { fd, stat, bytes } => {
          // Without a size, or with one there is no room for, the reads go
          // on without it: a size a file system made up does not fail them.
          let size = ready!(stat.poll(cx))
            .ok()
            .and_then(|stat| usize::try_from(stat.size).ok());
          let mut bytes = std::mem::take(bytes);
          if let Some(size) = size
            && size > bytes.len()
          {
            let rest = size - bytes.len();
            let _ = bytes
              .try_reserve_exact(rest.saturating_add(READ_TO_STRING_END_BYTES));
          }
          (fd.clone(), bytes)
        }
      };
      // A full `Vec` grows to at least this much room, and to twice its
      // size, so a file the stat did not size takes a number of reads that
      // grows with the log of its size.
      if bytes.len() == bytes.capacity() {
        bytes.reserve(DEFAULT_READ_TO_STRING_BYTES);
      }
      let offset = self.seekable.then_some(bytes.len() as u64);
      self.state = ReadToStringState::Reading {
        read: ops::Read::new(
          crate::api::resource::Descriptor::Os(fd.clone()),
          Tail(bytes),
          offset,
        ),
        fd,
      };
    }
  }
}

fn write_zero_error() -> io::Error {
  io::Error::new(io::ErrorKind::WriteZero, "failed to write whole buffer")
}

struct WriteTail {
  buf: Vec<u8>,
  offset: usize,
}

impl WriteTail {
  fn new(buf: Vec<u8>, offset: usize) -> Self {
    assert!(offset < buf.len(), "write tail must be non-empty");
    Self { buf, offset }
  }

  fn remaining(&self) -> usize {
    self.buf.len() - self.offset
  }
}

// SAFETY: `Vec<u8>` does not move its allocation under a shared borrow, and
// `offset` is immutable while the write owns `WriteTail`.
unsafe impl IoBuf for WriteTail {
  fn as_slice(&self) -> &[u8] {
    &self.buf[self.offset..]
  }
}

type WriteChainTicket = Ticket<(
  io::Result<()>,
  BufResult<usize, Vec<u8>>,
  io::Result<DirectResource>,
)>;

type WriteSyncChainTicket = Ticket<(
  io::Result<()>,
  BufResult<usize, Vec<u8>>,
  io::Result<()>,
  io::Result<DirectResource>,
)>;

pub struct WriteFile {
  state: WriteFileState,
  sync: bool,
}

enum WriteFileState {
  InvalidPath(ops::Nop),
  Init { path: CString, contents: Vec<u8> },
  Empty(Ticket<io::Result<()>>),
  EmptySync(Ticket<(io::Result<()>, io::Result<()>)>),
  Write(WriteChainTicket),
  WriteSync(WriteSyncChainTicket),
  WritingRest { file: DirectResource, write: ops::Write<WriteTail> },
  Syncing(ops::Fsync),
  Done,
}

enum WriteStep {
  Done(io::Result<()>),
  Next(WriteFileState),
}

impl WriteFileState {
  fn writing_rest(file: DirectResource, buf: Vec<u8>, offset: usize) -> Self {
    let write = ops::Write::new(
      Descriptor::Direct(file.clone()),
      WriteTail::new(buf, offset),
      Some(offset as u64),
    );
    Self::WritingRest { file, write }
  }
}

impl WriteFile {
  fn new(path: &Path, contents: Vec<u8>, sync: bool) -> Self {
    let state = match path_to_cstring(path) {
      Some(path) => WriteFileState::Init { path, contents },
      None => WriteFileState::InvalidPath(ops::Nop::new()),
    };
    Self { state, sync }
  }

  fn start_chain(
    cx: &mut Cx<'_>,
    path: CString,
    contents: Vec<u8>,
    sync: bool,
  ) -> WriteFileState {
    let flags = OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::TRUNCATE;
    if contents.is_empty() {
      if sync {
        WriteFileState::EmptySync(
          cx.chain()
            .openat(&Resource::cwd(), path, flags, DEFAULT_FILE_MODE, |f, c| {
              c.fsync(&f).close(f)
            })
            .submit(),
        )
      } else {
        WriteFileState::Empty(
          cx.chain()
            .openat(&Resource::cwd(), path, flags, DEFAULT_FILE_MODE, |f, c| {
              c.close(f)
            })
            .submit(),
        )
      }
    } else if sync {
      WriteFileState::WriteSync(
        cx.chain()
          .openat(&Resource::cwd(), path, flags, DEFAULT_FILE_MODE, |f, c| {
            c.write_at(&f, contents, 0).fsync(&f).keep(f)
          })
          .submit(),
      )
    } else {
      WriteFileState::Write(
        cx.chain()
          .openat(&Resource::cwd(), path, flags, DEFAULT_FILE_MODE, |f, c| {
            c.write_at(&f, contents, 0).keep(f)
          })
          .submit(),
      )
    }
  }

  fn finish_chain(
    open_res: io::Result<()>,
    (write_res, buf): BufResult<usize, Vec<u8>>,
    fsync_res: io::Result<()>,
    file_res: io::Result<DirectResource>,
  ) -> WriteStep {
    if let Err(err) = open_res {
      return WriteStep::Done(Err(err));
    }
    let written = match write_res {
      Ok(n) => n,
      Err(err) => return WriteStep::Done(Err(err)),
    };
    assert!(written <= buf.len(), "backend wrote past end of buffer");
    if written == 0 {
      return WriteStep::Done(Err(write_zero_error()));
    }
    if written == buf.len() {
      return WriteStep::Done(fsync_res);
    }
    let file = match file_res {
      Ok(file) => file,
      Err(err) => return WriteStep::Done(Err(err)),
    };
    WriteStep::Next(WriteFileState::writing_rest(file, buf, written))
  }

  fn finish_tail(
    file: DirectResource,
    (res, tail): BufResult<usize, WriteTail>,
    sync: bool,
  ) -> WriteStep {
    let written = match res {
      Ok(n) => n,
      Err(err) => return WriteStep::Done(Err(err)),
    };
    assert!(written <= tail.remaining(), "backend wrote past end of buffer");
    if written == 0 {
      return WriteStep::Done(Err(write_zero_error()));
    }
    let next_offset = tail.offset + written;
    if next_offset < tail.buf.len() {
      return WriteStep::Next(WriteFileState::writing_rest(
        file,
        tail.buf,
        next_offset,
      ));
    }
    if sync {
      return WriteStep::Next(WriteFileState::Syncing(ops::Fsync::new(
        Descriptor::Direct(file),
        false,
      )));
    }
    WriteStep::Done(Ok(()))
  }
}

impl OpModel for WriteFile {
  type Item = io::Result<()>;

  fn poll(&mut self, cx: &mut Cx<'_>) -> Step<Self::Item> {
    loop {
      let step = match &mut self.state {
        WriteFileState::InvalidPath(nop) => {
          let _ = ready!(nop.poll(cx));
          WriteStep::Done(Err(ops::nul_path_error()))
        }
        WriteFileState::Init { path, contents } => {
          let path = std::mem::take(path);
          let contents = std::mem::take(contents);
          WriteStep::Next(Self::start_chain(cx, path, contents, self.sync))
        }
        WriteFileState::Empty(ticket) => {
          WriteStep::Done(ready!(ticket.poll(cx)))
        }
        WriteFileState::EmptySync(ticket) => {
          let (open_res, fsync_res) = ready!(ticket.poll(cx));
          WriteStep::Done(open_res.and(fsync_res))
        }
        WriteFileState::Write(ticket) => {
          let (open_res, write_out, file_res) = ready!(ticket.poll(cx));
          Self::finish_chain(open_res, write_out, Ok(()), file_res)
        }
        WriteFileState::WriteSync(ticket) => {
          let (open_res, write_out, fsync_res, file_res) =
            ready!(ticket.poll(cx));
          Self::finish_chain(open_res, write_out, fsync_res, file_res)
        }
        WriteFileState::WritingRest { file, write } => {
          let out = ready!(write.poll(cx));
          Self::finish_tail(file.clone(), out, self.sync)
        }
        WriteFileState::Syncing(fsync) => {
          WriteStep::Done(ready!(fsync.poll(cx)))
        }
        WriteFileState::Done => panic!("WriteFile polled after completion"),
      };
      match step {
        WriteStep::Done(res) => {
          self.state = WriteFileState::Done;
          return Step::Done(res);
        }
        WriteStep::Next(next) => self.state = next,
      }
    }
  }
}

/// Writes `contents` to `path` relative to the current working directory,
/// creating the file if needed and truncating any existing contents.
///
/// A path containing a NUL byte fails with [`io::ErrorKind::InvalidInput`].
pub fn write<P: AsRef<Path>>(
  path: P,
  contents: impl Into<Vec<u8>>,
) -> Io<WriteFile> {
  Io::from_op(WriteFile::new(path.as_ref(), contents.into(), false))
}

/// Like [`write`], and flushes the file's data and metadata (`fsync`) before
/// completing.
///
/// A path containing a NUL byte fails with [`io::ErrorKind::InvalidInput`].
pub fn write_sync<P: AsRef<Path>>(
  path: P,
  contents: impl Into<Vec<u8>>,
) -> Io<WriteFile> {
  Io::from_op(WriteFile::new(path.as_ref(), contents.into(), true))
}

/// Opens a directory reader relative to the current working directory.
///
/// A path containing a NUL byte fails with [`io::ErrorKind::InvalidInput`].
pub fn read_dir<P: AsRef<Path>>(path: P) -> Io<OpenReadDir> {
  let parent = path.as_ref().to_path_buf();
  let state = match path_to_cstring(path.as_ref()) {
    Some(path) => OpenReadDirState::Opening(open_dir(Resource::cwd(), path)),
    None => OpenReadDirState::InvalidPath(ops::Nop::new()),
  };
  Io::from_op(OpenReadDir { state, parent, entries: Vec::new() })
}

/// Reads metadata for a path relative to the current working directory, following symlinks.
///
/// A path containing a NUL byte fails with [`io::ErrorKind::InvalidInput`].
pub fn metadata<P: AsRef<Path>>(path: P) -> Io<ops::Stat> {
  stat_path(path.as_ref(), true)
}

/// Reads metadata for a path relative to the current working directory, without following symlinks.
///
/// A path containing a NUL byte fails with [`io::ErrorKind::InvalidInput`].
pub fn symlink_metadata<P: AsRef<Path>>(path: P) -> Io<ops::Stat> {
  stat_path(path.as_ref(), false)
}

fn stat_path(path: &Path, follow_symlinks: bool) -> Io<ops::Stat> {
  match path_to_cstring(path) {
    Some(path) => metadata_cstring(path, follow_symlinks),
    None => Io::from_op(ops::Stat::new(ops::StatOf::InvalidPath)),
  }
}

/// Reads metadata for a C string path relative to the current working directory.
pub fn metadata_cstring(
  path: std::ffi::CString,
  follow_symlinks: bool,
) -> Io<ops::Stat> {
  crate::api::statat(&Resource::cwd(), path, follow_symlinks)
}

/// Reads the target of a symbolic link relative to the current working directory.
///
/// A path containing a NUL byte fails with [`io::ErrorKind::InvalidInput`].
pub fn read_link<P: AsRef<Path>>(path: P) -> Io<ReadLink> {
  Io::from_op(match path_to_cstring(path.as_ref()) {
    Some(path) => ReadLink::new(path),
    None => ReadLink {
      path: CString::default(),
      state: ReadLinkState::InvalidPath(ops::Nop::new()),
    },
  })
}

/// Reads a UTF-8 file into a string relative to the current working directory.
///
/// A path containing a NUL byte fails with [`io::ErrorKind::InvalidInput`].
pub fn read_to_string<P: AsRef<Path>>(path: P) -> Io<ReadToString> {
  Io::from_op(match path_to_cstring(path.as_ref()) {
    Some(path) => ReadToString::new(path),
    None => ReadToString {
      state: ReadToStringState::InvalidPath(ops::Nop::new()),
      sized: false,
      seekable: true,
    },
  })
}

/// Creates a directory relative to the current working directory.
pub fn create_dir(path: std::ffi::CString, mode: FileMode) -> Io<ops::MkdirAt> {
  crate::api::mkdirat(&Resource::cwd(), path, mode)
}

/// Renames a path relative to the current working directory.
pub fn rename(
  old_path: std::ffi::CString,
  new_path: std::ffi::CString,
) -> Io<ops::RenameAt> {
  crate::api::renameat(&Resource::cwd(), old_path, &Resource::cwd(), new_path)
}

/// Removes a file relative to the current working directory.
pub fn remove_file(path: std::ffi::CString) -> Io<ops::UnlinkAt> {
  crate::api::unlinkat(&Resource::cwd(), path, UnlinkKind::File)
}

/// Removes an empty directory relative to the current working directory.
pub fn remove_dir(path: std::ffi::CString) -> Io<ops::UnlinkAt> {
  crate::api::unlinkat(&Resource::cwd(), path, UnlinkKind::Directory)
}

/// Recursively removes a directory relative to the current working directory.
pub fn remove_dir_all(path: std::ffi::CString) -> Io<RemoveDirAll> {
  Io::from_op(RemoveDirAll::new(path))
}

/// `None` if the path contains a NUL byte.
fn path_to_cstring(path: &std::path::Path) -> Option<CString> {
  CString::new(path.as_os_str().as_encoded_bytes()).ok()
}

#[cfg(test)]
mod open_options_tests {
  use super::*;

  #[test]
  fn flags_follow_std_validation() {
    let o = OpenOptions::new;
    let invalid = [
      o().truncate(true),
      o().read(true).truncate(true),
      o().read(true).create(true),
      o().read(true).create_new(true),
      o().append(true).truncate(true),
      o().write(true).append(true).truncate(true),
    ];
    for opts in invalid {
      assert!(opts.flags().is_err(), "{opts:?}");
    }

    let valid = [
      (o(), OpenFlags::READ),
      (o().write(true).truncate(true), OpenFlags::WRITE | OpenFlags::TRUNCATE),
      (o().write(true).create(true), OpenFlags::WRITE | OpenFlags::CREATE),
      (o().append(true).create(true), OpenFlags::APPEND | OpenFlags::CREATE),
      (
        o().append(true).truncate(true).create_new(true),
        OpenFlags::APPEND
          | OpenFlags::TRUNCATE
          | OpenFlags::CREATE
          | OpenFlags::EXCLUSIVE,
      ),
      (
        o().read(true).write(true).create_new(true),
        OpenFlags::READ
          | OpenFlags::WRITE
          | OpenFlags::CREATE
          | OpenFlags::EXCLUSIVE,
      ),
    ];
    for (opts, flags) in valid {
      assert_eq!(opts.flags(), Ok(flags), "{opts:?}");
    }
  }

  #[test]
  fn invalid_options_complete_without_io() {
    use crate::backend::op::Op as BackendOp;
    use crate::backend::testing::ScriptedBackend;
    use std::{cell::RefCell, rc::Rc};

    let backend = ScriptedBackend::new();
    let lio = crate::Lio::new_with_backend(backend.clone(), 1).unwrap();
    let result = Rc::new(RefCell::new(None));
    let out = Rc::clone(&result);
    OpenOptions::new()
      .truncate(true)
      .open(c"file".to_owned())
      .with_lio(&lio)
      .when_done(move |res| *out.borrow_mut() = Some(res));

    // The error arrives from the driver, after a nop, never inline.
    assert!(result.borrow().is_none());
    lio.try_run().unwrap();
    let id = backend.in_flight()[0];
    assert!(matches!(backend.op(id), Some(BackendOp::Nop)));
    backend.complete(id, 0);
    lio.try_run().unwrap();

    let Some(Err(err)) = result.borrow_mut().take() else {
      panic!("invalid options must fail");
    };
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    assert!(backend.in_flight().is_empty());
  }
}

#[cfg(test)]
mod write_file_tests {
  use super::*;
  use crate::backend::op::Op as BackendOp;
  use crate::backend::testing::ScriptedBackend;
  use std::{cell::RefCell, rc::Rc};

  fn start_write(
    lio: &crate::Lio,
    io: Io<WriteFile>,
  ) -> Rc<RefCell<Option<io::Result<()>>>> {
    let result = Rc::new(RefCell::new(None));
    let out = Rc::clone(&result);
    io.with_lio(lio).when_done(move |res| *out.borrow_mut() = Some(res));
    result
  }

  fn next_op(backend: &ScriptedBackend, lio: &crate::Lio) -> (u64, BackendOp) {
    lio.try_run().unwrap();
    let in_flight = backend.in_flight();
    assert_eq!(in_flight.len(), 1);
    let id = in_flight[0];
    let op = backend.op(id).expect("in-flight op missing");
    (id, op)
  }

  fn write_bytes_and_offset(op: BackendOp) -> (Vec<u8>, Option<u64>) {
    let BackendOp::Write { iovecs, iov_count, offset, .. } = op else {
      panic!("expected Op::Write");
    };
    assert_eq!(iov_count, 1);
    // SAFETY: the op is still in flight, so the lent iovec and buffer live.
    let raw = unsafe { iovecs.as_ref() };
    // SAFETY: `raw` points to the initialized bytes of the write buffer.
    let bytes = unsafe { std::slice::from_raw_parts(raw.ptr, raw.len) };
    (bytes.to_vec(), offset)
  }

  #[test]
  fn short_write_continues_until_complete() {
    let backend = ScriptedBackend::new();
    let lio = crate::Lio::new_with_backend(backend.clone(), 4).unwrap();
    let result = start_write(&lio, write("out.bin", b"0123456789"));

    let (id, op) = next_op(&backend, &lio);
    let BackendOp::OpenAt { flags, mode, .. } = op else {
      panic!("expected Op::OpenAt");
    };
    assert_eq!(
      flags,
      OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::TRUNCATE
    );
    assert_eq!(mode, DEFAULT_FILE_MODE);
    backend.complete(id, 10);

    let (id, op) = next_op(&backend, &lio);
    assert_eq!(write_bytes_and_offset(op), (b"0123456789".to_vec(), Some(0)));
    backend.complete(id, 3);

    let (id, op) = next_op(&backend, &lio);
    assert_eq!(write_bytes_and_offset(op), (b"3456789".to_vec(), Some(3)));
    backend.complete(id, 4);

    let (id, op) = next_op(&backend, &lio);
    assert_eq!(write_bytes_and_offset(op), (b"789".to_vec(), Some(7)));
    backend.complete(id, 3);

    lio.try_run().unwrap();
    assert!(result.borrow_mut().take().unwrap().is_ok());
    assert!(backend.in_flight().is_empty());
  }

  #[test]
  fn write_sync_short_write_syncs_after_remaining_bytes() {
    let backend = ScriptedBackend::new();
    let lio = crate::Lio::new_with_backend(backend.clone(), 4).unwrap();
    let result = start_write(&lio, write_sync("out.bin", b"abcdefgh"));

    let (id, op) = next_op(&backend, &lio);
    assert!(matches!(op, BackendOp::OpenAt { .. }));
    backend.complete(id, 11);

    let (id, op) = next_op(&backend, &lio);
    assert_eq!(write_bytes_and_offset(op), (b"abcdefgh".to_vec(), Some(0)));
    backend.complete(id, 3);

    let (id, op) = next_op(&backend, &lio);
    assert_eq!(write_bytes_and_offset(op), (b"defgh".to_vec(), Some(3)));
    backend.complete(id, 5);

    let (id, op) = next_op(&backend, &lio);
    assert!(matches!(op, BackendOp::Fsync { data_only: false, .. }));
    backend.complete(id, 0);

    lio.try_run().unwrap();
    assert!(result.borrow_mut().take().unwrap().is_ok());
    assert!(backend.in_flight().is_empty());
  }

  #[test]
  fn write_zero_fails_on_initial_and_tail_writes() {
    let backend = ScriptedBackend::new();
    let lio = crate::Lio::new_with_backend(backend.clone(), 4).unwrap();

    let result = start_write(&lio, write("out.bin", b"hello"));
    let (id, _) = next_op(&backend, &lio);
    backend.complete(id, 10);
    let (id, _) = next_op(&backend, &lio);
    backend.complete(id, 0);
    lio.try_run().unwrap();
    let err = result.borrow_mut().take().unwrap().unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::WriteZero);

    let result = start_write(&lio, write("out.bin", b"hello"));
    let (id, _) = next_op(&backend, &lio);
    backend.complete(id, 10);
    let (id, _) = next_op(&backend, &lio);
    backend.complete(id, 2);
    let (id, op) = next_op(&backend, &lio);
    assert_eq!(write_bytes_and_offset(op), (b"llo".to_vec(), Some(2)));
    backend.complete(id, 0);
    lio.try_run().unwrap();
    let err = result.borrow_mut().take().unwrap().unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::WriteZero);
    assert!(backend.in_flight().is_empty());
  }

  #[test]
  fn empty_write_skips_write_and_write_sync_fsyncs() {
    let backend = ScriptedBackend::new();
    let lio = crate::Lio::new_with_backend(backend.clone(), 4).unwrap();

    let result = start_write(&lio, write("empty.bin", []));
    let (id, op) = next_op(&backend, &lio);
    assert!(matches!(op, BackendOp::OpenAt { .. }));
    backend.complete(id, 10);
    lio.try_run().unwrap();
    assert!(result.borrow_mut().take().unwrap().is_ok());
    assert!(backend.in_flight().is_empty());

    let result = start_write(&lio, write_sync("empty.bin", []));
    let (id, op) = next_op(&backend, &lio);
    assert!(matches!(op, BackendOp::OpenAt { .. }));
    backend.complete(id, 10);
    let (id, op) = next_op(&backend, &lio);
    assert!(matches!(op, BackendOp::Fsync { data_only: false, .. }));
    backend.complete(id, 0);
    lio.try_run().unwrap();
    assert!(result.borrow_mut().take().unwrap().is_ok());
    assert!(backend.in_flight().is_empty());
  }

  #[test]
  fn write_sync_propagates_fsync_errors() {
    let backend = ScriptedBackend::new();
    let lio = crate::Lio::new_with_backend(backend.clone(), 4).unwrap();

    let result = start_write(&lio, write_sync("a.bin", []));
    let (id, _) = next_op(&backend, &lio);
    backend.complete(id, 10);
    let (id, _) = next_op(&backend, &lio);
    backend.complete(id, -5);
    lio.try_run().unwrap();
    assert_eq!(
      result.borrow_mut().take().unwrap().unwrap_err().raw_os_error(),
      Some(5)
    );

    let result = start_write(&lio, write_sync("b.bin", b"abcd"));
    let (id, _) = next_op(&backend, &lio);
    backend.complete(id, 10);
    let (id, _) = next_op(&backend, &lio);
    backend.complete(id, 4);
    let (id, _) = next_op(&backend, &lio);
    backend.complete(id, -5);
    lio.try_run().unwrap();
    assert_eq!(
      result.borrow_mut().take().unwrap().unwrap_err().raw_os_error(),
      Some(5)
    );

    let result = start_write(&lio, write_sync("c.bin", b"abcd"));
    let (id, _) = next_op(&backend, &lio);
    backend.complete(id, 10);
    let (id, _) = next_op(&backend, &lio);
    backend.complete(id, 2);
    let (id, op) = next_op(&backend, &lio);
    assert_eq!(write_bytes_and_offset(op), (b"cd".to_vec(), Some(2)));
    backend.complete(id, 2);
    let (id, op) = next_op(&backend, &lio);
    assert!(matches!(op, BackendOp::Fsync { data_only: false, .. }));
    backend.complete(id, -5);
    lio.try_run().unwrap();
    assert_eq!(
      result.borrow_mut().take().unwrap().unwrap_err().raw_os_error(),
      Some(5)
    );
  }

  #[test]
  fn open_and_write_errors_propagate() {
    let backend = ScriptedBackend::new();
    let lio = crate::Lio::new_with_backend(backend.clone(), 4).unwrap();

    let result = start_write(&lio, write("missing/file", b"ab"));
    let (id, _) = next_op(&backend, &lio);
    backend.complete(id, -2);
    lio.try_run().unwrap();
    assert_eq!(
      result.borrow_mut().take().unwrap().unwrap_err().raw_os_error(),
      Some(2)
    );

    let result = start_write(&lio, write("full", b"ab"));
    let (id, _) = next_op(&backend, &lio);
    backend.complete(id, 10);
    let (id, _) = next_op(&backend, &lio);
    backend.complete(id, -28);
    lio.try_run().unwrap();
    assert_eq!(
      result.borrow_mut().take().unwrap().unwrap_err().raw_os_error(),
      Some(28)
    );

    let result = start_write(&lio, write("tail", b"ab"));
    let (id, _) = next_op(&backend, &lio);
    backend.complete(id, 10);
    let (id, _) = next_op(&backend, &lio);
    backend.complete(id, 1);
    let (id, _) = next_op(&backend, &lio);
    backend.complete(id, -28);
    lio.try_run().unwrap();
    assert_eq!(
      result.borrow_mut().take().unwrap().unwrap_err().raw_os_error(),
      Some(28)
    );
  }

  #[test]
  fn nul_path_completes_via_nop_without_io() {
    let backend = ScriptedBackend::new();
    let lio = crate::Lio::new_with_backend(backend.clone(), 4).unwrap();

    for io in [write("bad\0path", b"x"), write_sync("bad\0path", b"x")] {
      let result = start_write(&lio, io);
      assert!(result.borrow().is_none());
      let (id, op) = next_op(&backend, &lio);
      assert!(matches!(op, BackendOp::Nop));
      backend.complete(id, 0);
      lio.try_run().unwrap();
      let err = result.borrow_mut().take().unwrap().unwrap_err();
      assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
      assert!(backend.in_flight().is_empty());
    }
  }
}
