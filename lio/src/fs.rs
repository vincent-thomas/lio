//! High-level filesystem types ([`File`], [`OpenOptions`], [`ReadDir`]) and path helpers.
//!
//! [`File`] wraps a [`Handle`] transparently (OS descriptor or ring-registered
//! fixed slot) and exposes positional `read_at` / `write_at`, multi-step
//! `read_exact_at` / `write_all_at`, metadata, synchronization, and directory
//! traversal helpers (`read_to_string`, `write`, `remove_dir_all`).

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use crate::alloc::AllocHandle;
use crate::api::{
  CPath, DirEntryView, FileMode, FileTimeUpdate, FileType, IntoPath, OpenFlags,
  ReadDirBuf, UnlinkKind, ops as api_ops,
};
use crate::buf::{BufResult, IoBuf, IoBufMut, Slice};
use crate::chain::{Chain, chain};
use crate::error::{Error, ErrorKind, Reason, Result};
use crate::handle::{AsDirHandle, DirHandle, Handle};
use crate::io::SpareTail;
use crate::model::{Cx, Io, OpModel, Step, Transition};

const DEFAULT_READ_DIR_SCRATCH_BYTES: usize = 4096;
const DEFAULT_READ_DIR_ENTRIES_CAP: usize = 32;
const DEFAULT_READ_LINK_BYTES: usize = 256;
const DEFAULT_READ_TO_STRING_BYTES: usize = 64 * 1024;
const READ_TO_STRING_END_BYTES: usize = 32;
const DEFAULT_REMOVE_DIR_ALL_SCRATCH_BYTES: usize = 4096;
const DEFAULT_REMOVE_DIR_ALL_ENTRIES_CAP: usize = 32;
const REMOVE_DIR_ALL_CONCURRENCY: usize = 16;

const DEFAULT_FILE_MODE: FileMode = match FileMode::from_octal(0o666) {
  Some(mode) => mode,
  None => panic!("0o666 is a valid file mode"),
};

fn os_string_from_bytes(bytes: &[u8]) -> OsString {
  #[cfg(feature = "backend_impls")]
  {
    crate::backend::impls::bytes_to_os_string(bytes)
  }
  #[cfg(not(feature = "backend_impls"))]
  {
    OsString::from(String::from_utf8_lossy(bytes).into_owned())
  }
}

pub struct File(Handle);

handle_newtype!(File(Handle));

impl File {
  #[inline]
  pub fn read_at<B: IoBufMut + 'static>(
    &self,
    buf: B,
    offset: u64,
  ) -> Io<api_ops::Read<B>> {
    crate::api::read_at(self, buf, offset)
  }

  #[inline]
  pub fn write_at<B: IoBuf + 'static>(
    &self,
    buf: B,
    offset: u64,
  ) -> Io<api_ops::Write<B>> {
    crate::api::write_at(self, buf, offset)
  }

  #[inline]
  pub fn sync_all(&self) -> Io<api_ops::Fsync> {
    crate::api::fsync(self)
  }

  #[inline]
  pub fn sync_data(&self) -> Io<api_ops::Fsync> {
    crate::api::fdatasync(self)
  }

  #[inline]
  pub fn set_len(&self, len: u64) -> Io<api_ops::Ftruncate> {
    crate::api::ftruncate(self, len)
  }

  #[inline]
  pub fn set_times(
    &self,
    accessed: FileTimeUpdate,
    modified: FileTimeUpdate,
  ) -> Io<api_ops::SetTimes> {
    crate::api::futimens(self, accessed, modified)
  }

  #[inline]
  pub fn metadata(&self) -> Io<api_ops::Stat> {
    crate::api::fstat(self)
  }
}

pub struct Directory(Handle);

handle_newtype!(Directory(Handle));

impl AsDirHandle for Directory {
  #[inline]
  fn to_dir_handle(&self) -> Result<DirHandle> {
    DirHandle::try_from_handle(&self.0)
  }
}

impl AsDirHandle for &Directory {
  #[inline]
  fn to_dir_handle(&self) -> Result<DirHandle> {
    DirHandle::try_from_handle(&self.0)
  }
}

impl Directory {
  #[inline]
  pub fn open(path: impl IntoPath) -> Io<ops::OpenDirectory> {
    Io::new(ops::OpenDirectory::new(open_dir(
      Ok(DirHandle::cwd()),
      path.into_cpath(),
    )))
  }

  #[inline]
  pub fn readdir(&self, buf: ReadDirBuf) -> Io<api_ops::ReadDir> {
    crate::api::readdir(self, buf)
  }

  #[inline]
  pub fn sync_all(&self) -> Io<api_ops::Fsync> {
    crate::api::fsync(self)
  }
}

fn open_dir(parent: Result<DirHandle>, path: Result<CPath>) -> api_ops::OpenAt {
  api_ops::OpenAt::new(
    parent,
    path,
    Ok(OpenFlags::READ | OpenFlags::DIRECTORY),
    FileMode::empty(),
  )
}

#[derive(Debug, Clone)]
pub struct DirEntry {
  parent: PathBuf,
  file_name: OsString,
  file_type: Option<FileType>,
  ino: Option<u64>,
}

impl DirEntry {
  fn from_view(parent: PathBuf, view: DirEntryView<'_>) -> Self {
    Self {
      parent,
      file_name: os_string_from_bytes(view.name),
      file_type: view.file_type,
      ino: view.ino,
    }
  }

  #[inline]
  pub fn file_name(&self) -> &OsStr {
    &self.file_name
  }

  #[inline]
  pub fn path(&self) -> PathBuf {
    self.parent.join(&self.file_name)
  }

  #[inline]
  pub const fn file_type(&self) -> Option<FileType> {
    self.file_type
  }

  #[inline]
  pub const fn ino(&self) -> Option<u64> {
    self.ino
  }
}

#[derive(Debug)]
pub struct ReadDir {
  entries: std::vec::IntoIter<Result<DirEntry>>,
}

impl ReadDir {
  fn new(entries: Vec<Result<DirEntry>>) -> Self {
    Self { entries: entries.into_iter() }
  }
}

impl Iterator for ReadDir {
  type Item = Result<DirEntry>;

  #[inline]
  fn next(&mut self) -> Option<Self::Item> {
    self.entries.next()
  }
}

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
  #[inline]
  fn default() -> Self {
    Self::new()
  }
}

impl OpenOptions {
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

  pub const fn read(mut self, read: bool) -> Self {
    self.read = read;
    self
  }

  pub const fn write(mut self, write: bool) -> Self {
    self.write = write;
    self
  }

  pub const fn append(mut self, append: bool) -> Self {
    self.append = append;
    self
  }

  pub const fn truncate(mut self, truncate: bool) -> Self {
    self.truncate = truncate;
    self
  }

  pub const fn create(mut self, create: bool) -> Self {
    self.create = create;
    self
  }

  pub const fn create_new(mut self, create_new: bool) -> Self {
    self.create_new = create_new;
    self
  }

  pub const fn mode(mut self, mode: FileMode) -> Self {
    self.mode = mode;
    self
  }

  pub fn open(self, path: impl IntoPath) -> Io<ops::OpenFile> {
    Io::new(ops::OpenFile::new(
      api_ops::OpenAt::new(
        Ok(DirHandle::cwd()),
        path.into_cpath(),
        self.flags(),
        self.mode,
      )
      .os_handle(),
    ))
  }

  fn flags(&self) -> Result<OpenFlags> {
    if self.append {
      if self.truncate && !self.create_new {
        return Err(Error::new(ErrorKind::InvalidInput));
      }
    } else if !self.write && (self.truncate || self.create || self.create_new) {
      return Err(Error::new(ErrorKind::InvalidInput));
    }
    let mut flags = OpenFlags::empty();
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

pub mod ops {
  //! Concrete [`OpModel`] state types returned by [`crate::fs`].

  use super::*;
  use crate::api::ops;

  pub struct OpenFile {
    inner: ops::OpenAt,
  }

  impl OpenFile {
    #[inline]
    pub(super) fn new(inner: ops::OpenAt) -> Self {
      Self { inner }
    }
  }

  impl OpModel for OpenFile {
    type Item = Result<File>;

    #[inline]
    fn poll<'a>(&mut self, mut cx: Cx<'a>) -> Step<'a, Self::Item> {
      let res = crate::ready!(cx, self.inner);
      Step::Done(res.map(File::from), cx)
    }
  }

  pub struct OpenDirectory {
    inner: ops::OpenAt,
  }

  impl OpenDirectory {
    #[inline]
    pub(super) fn new(inner: ops::OpenAt) -> Self {
      Self { inner }
    }
  }

  impl OpModel for OpenDirectory {
    type Item = Result<Directory>;

    #[inline]
    fn poll<'a>(&mut self, mut cx: Cx<'a>) -> Step<'a, Self::Item> {
      let res = crate::ready!(cx, self.inner);
      Step::Done(res.map(Directory::from), cx)
    }
  }

  crate::op_states! {
    pub struct OpenReadDir(OpenReadDirState) -> Result<ReadDir> {
      fields {
        parent: PathBuf,
        fd: Option<Handle>,
        entries: Vec<Result<DirEntry>>,
      }
      states(this, cx) {
        Opening(open: ops::OpenAt) => {
          let fd = crate::try_ready!(cx, *open);
          let buf = ReadDirBuf::with_capacity_in(
            DEFAULT_READ_DIR_SCRATCH_BYTES,
            DEFAULT_READ_DIR_ENTRIES_CAP,
            cx.alloc(),
          );
          let read = ops::ReadDir::new(fd.clone(), buf);
          this.fd = Some(fd);
          Transition::Next(OpenReadDirState::Reading(read))
        }
        Reading(read: ops::ReadDir) => {
          let buf = crate::try_ready!(cx, *read);
          let eof = buf.result.eof;
          if !eof {
            assert!(
              buf.result.entries > 0,
              "lio::fs::read_dir made no progress before EOF"
            );
          }
          let parent = &this.parent;
          this.entries.extend(
            buf.iter().map(|entry| Ok(DirEntry::from_view(parent.clone(), entry))),
          );
          if eof {
            let entries = core::mem::take(&mut this.entries);
            Transition::Done(Ok(ReadDir::new(entries)))
          } else {
            let fd = this.fd.as_ref().unwrap_or_else(|| unreachable!()).clone();
            Transition::Next(OpenReadDirState::Reading(ops::ReadDir::new(fd, buf)))
          }
        }
      }
    }
  }

  impl OpenReadDir {
    pub(super) fn new(open: ops::OpenAt, parent: PathBuf) -> Self {
      Self::from_parts(
        OpenReadDirState::Opening(open),
        parent,
        None,
        Vec::new(),
      )
    }
  }

  crate::op_states! {
    pub struct ReadLink(ReadLinkState) -> Result<PathBuf> {
      fields {
        path: Result<CPath>,
      }
      states(this, cx) {
        Reading(read: ops::ReadlinkAt<Vec<u8, AllocHandle>>) => {
          let (res, buf) = crate::ready!(cx, *read);
          let n = crate::try_ok!(cx, res);
          if n == buf.capacity() {
            let next_len = buf.capacity().saturating_mul(2).max(1);
            assert!(next_len > buf.capacity(), "read_link buffer cannot grow");
            let next_buf = Vec::with_capacity_in(next_len, cx.alloc());
            let op = ops::ReadlinkAt::new(
              Ok(DirHandle::cwd()),
              this.path.clone(),
              next_buf,
            );
            Transition::Next(ReadLinkState::Reading(op))
          } else {
            Transition::Done(Ok(PathBuf::from(os_string_from_bytes(&buf))))
          }
        }
      }
    }
  }

  impl ReadLink {
    pub(super) fn new(
      op: ops::ReadlinkAt<Vec<u8, AllocHandle>>,
      cpath: Result<CPath>,
    ) -> Self {
      Self::from_parts(ReadLinkState::Reading(op), cpath)
    }
  }

  crate::op_states! {
    pub struct ReadBytes(ReadBytesState) -> Result<Vec<u8>> {
      fields {
        fd: Option<Handle>,
        bytes: Vec<u8>,
        sized: bool,
        seekable: bool,
      }
      states(this, cx) {
        Opening(open: ops::OpenAt) => {
          let fd = crate::try_ready!(cx, *open);
          this.fd = Some(fd.clone());
          let mut buf = Vec::with_capacity(DEFAULT_READ_TO_STRING_BYTES);
          let op = ops::Read::new(fd, SpareTail(core::mem::take(&mut buf)), Some(0));
          Transition::Next(ReadBytesState::Reading(op))
        }
        Reading(read: ops::Read<SpareTail<alloc_crate::alloc::Global>>) => {
          let (res, SpareTail(mut bytes)) = crate::ready!(cx, *read);
          match res {
            Ok(0) => Transition::Done(Ok(bytes)),
            Ok(_) if !this.sized && bytes.len() == bytes.capacity() => {
              this.sized = true;
              this.bytes = bytes;
              let fd = this.fd.as_ref().unwrap_or_else(|| unreachable!()).clone();
              let stat = ops::Stat::new(ops::TargetSpec::Fd(fd));
              Transition::Next(ReadBytesState::Sizing(stat))
            }
            Ok(_) => {
              if bytes.len() == bytes.capacity() {
                bytes.reserve(DEFAULT_READ_TO_STRING_BYTES);
              }
              let offset = this.seekable.then_some(bytes.len() as u64);
              let fd = this.fd.as_ref().unwrap_or_else(|| unreachable!()).clone();
              Transition::Next(ReadBytesState::Reading(ops::Read::new(
                fd,
                SpareTail(bytes),
                offset,
              )))
            }
            Err(err) if this.seekable && err.kind() == ErrorKind::NotSeekable => {
              this.seekable = false;
              if bytes.len() == bytes.capacity() {
                bytes.reserve(DEFAULT_READ_TO_STRING_BYTES);
              }
              let fd = this.fd.as_ref().unwrap_or_else(|| unreachable!()).clone();
              Transition::Next(ReadBytesState::Reading(ops::Read::new(
                fd,
                SpareTail(bytes),
                None,
              )))
            }
            Err(err) => Transition::Done(Err(err)),
          }
        }
        Sizing(stat: ops::Stat) => {
          let size = crate::ready!(cx, *stat)
            .ok()
            .and_then(|st| usize::try_from(st.size).ok());
          let mut bytes = core::mem::take(&mut this.bytes);
          if let Some(sz) = size
            && sz > bytes.len()
          {
            let rest = sz - bytes.len();
            let _ =
              bytes.try_reserve_exact(rest.saturating_add(READ_TO_STRING_END_BYTES));
          }
          if bytes.len() == bytes.capacity() {
            bytes.reserve(DEFAULT_READ_TO_STRING_BYTES);
          }
          let offset = this.seekable.then_some(bytes.len() as u64);
          let fd = this.fd.as_ref().unwrap_or_else(|| unreachable!()).clone();
          Transition::Next(ReadBytesState::Reading(ops::Read::new(
            fd,
            SpareTail(bytes),
            offset,
          )))
        }
      }
    }
  }

  pub struct ReadToString {
    inner: ReadBytes,
  }

  impl ReadBytes {
    pub(super) fn new(open: ops::OpenAt) -> Self {
      Self::from_parts(
        ReadBytesState::Opening(open),
        None,
        Vec::new(),
        false,
        true,
      )
    }
  }

  impl ReadToString {
    #[inline]
    pub(super) fn new(inner: ReadBytes) -> Self {
      Self { inner }
    }
  }

  impl OpModel for ReadToString {
    type Item = Result<String>;

    fn poll<'a>(&mut self, mut cx: Cx<'a>) -> Step<'a, Self::Item> {
      let bytes = crate::try_ready!(cx, self.inner);
      let res = String::from_utf8(bytes).map_err(|_| {
        Error::with_reason(ErrorKind::InvalidData, Reason::InvalidUtf8)
      });
      Step::Done(res, cx)
    }
  }

  type EmptyChain = Chain<(Io<ops::OpenAt>, Io<ops::Close>)>;

  type EmptySyncChain =
    Chain<(Io<ops::OpenAt>, Io<ops::Fsync>, Io<ops::Close>)>;

  type WriteChain = Chain<(Io<ops::OpenAt>, Io<ops::Write<Vec<u8>>>)>;

  type WriteSyncChain =
    Chain<(Io<ops::OpenAt>, Io<ops::Write<Vec<u8>>>, Io<ops::Fsync>)>;

  pub struct WriteFile {
    state: WriteFileState,
    sync: bool,
  }

  enum WriteFileState {
    Init { path: Result<CPath>, contents: Vec<u8> },
    Empty(Io<EmptyChain>),
    EmptySync(Io<EmptySyncChain>),
    Write(Io<WriteChain>),
    WriteSync(Io<WriteSyncChain>),
    WritingTail { file: Handle, write: ops::Write<Slice<Vec<u8>>> },
    Syncing { _file: Handle, fsync: ops::Fsync },
  }

  impl WriteFile {
    pub(super) fn new(
      path: Result<CPath>,
      contents: Vec<u8>,
      sync: bool,
    ) -> Self {
      Self { state: WriteFileState::Init { path, contents }, sync }
    }

    fn start(
      path: CPath,
      contents: Vec<u8>,
      sync: bool,
      linked_sqes: bool,
    ) -> WriteFileState {
      let flags = OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::TRUNCATE;
      let open =
        crate::api::openat(&DirHandle::cwd(), path, flags, DEFAULT_FILE_MODE);
      match (contents.is_empty(), sync && (contents.is_empty() || linked_sqes))
      {
        (true, false) => WriteFileState::Empty(
          chain()
            .with_handle(open, |f, c| c.push(crate::api::close(f)).build()),
        ),
        (true, true) => {
          WriteFileState::EmptySync(chain().with_handle(open, |f, c| {
            c.push(crate::api::fsync(&f)).push(crate::api::close(f)).build()
          }))
        }
        (false, false) => {
          WriteFileState::Write(chain().with_handle(open, |f, c| {
            c.push(crate::api::write_at(&f, contents, 0)).build()
          }))
        }
        (false, true) => {
          WriteFileState::WriteSync(chain().with_handle(open, |f, c| {
            c.push(crate::api::write_at(&f, contents, 0))
              .push(crate::api::fsync(&f))
              .build()
          }))
        }
      }
    }

    fn finish_initial(
      file_res: Result<Handle>,
      (write_res, buf): BufResult<usize, Vec<u8>>,
      fsync_res: Option<Result<()>>,
      sync: bool,
    ) -> Transition<WriteFileState, Result<()>> {
      let file = match file_res {
        Ok(f) => f,
        Err(err) => return Transition::Done(Err(err)),
      };
      let written = match write_res {
        Ok(n) => n,
        Err(err) => return Transition::Done(Err(err)),
      };
      assert!(written <= buf.len(), "backend wrote past end of buffer");
      if written == 0 {
        return Transition::Done(Err(Error::write_zero()));
      }
      if written == buf.len() {
        if let Some(res) = fsync_res {
          return Transition::Done(res);
        }
        if sync {
          let fsync = ops::Fsync::new(file.clone(), false);
          return Transition::Next(WriteFileState::Syncing {
            _file: file,
            fsync,
          });
        }
        return Transition::Done(Ok(()));
      }
      let len = buf.len();
      let write = ops::Write::new(
        file.clone(),
        Slice::new(buf, written, len),
        Some(written as u64),
      );
      Transition::Next(WriteFileState::WritingTail { file, write })
    }

    fn finish_tail(
      file: Handle,
      (res, slice): BufResult<usize, Slice<Vec<u8>>>,
      sync: bool,
    ) -> Transition<WriteFileState, Result<()>> {
      let written = match res {
        Ok(n) => n,
        Err(err) => return Transition::Done(Err(err)),
      };
      let start = slice.start();
      let end = slice.end();
      assert!(written <= end - start, "backend wrote past end of buffer");
      if written == 0 {
        return Transition::Done(Err(Error::write_zero()));
      }
      let next = start + written;
      let buf = slice.into_inner();
      if next < end {
        let write = ops::Write::new(
          file.clone(),
          Slice::new(buf, next, end),
          Some(next as u64),
        );
        return Transition::Next(WriteFileState::WritingTail { file, write });
      }
      if sync {
        let fsync = ops::Fsync::new(file.clone(), false);
        return Transition::Next(WriteFileState::Syncing {
          _file: file,
          fsync,
        });
      }
      Transition::Done(Ok(()))
    }
  }

  impl OpModel for WriteFile {
    type Item = Result<()>;

    fn poll<'a>(&mut self, mut cx: Cx<'a>) -> Step<'a, Self::Item> {
      loop {
        let tr = match &mut self.state {
          WriteFileState::Init { path, contents } => match path.clone() {
            Ok(p) => {
              let linked = cx
                .caps()
                .flags
                .contains(crate::backend::sys::CapFlags::LINKED_SQES);
              Transition::Next(Self::start(
                p,
                core::mem::take(contents),
                self.sync,
                linked,
              ))
            }
            Err(err) => Transition::Done(Err(err)),
          },
          WriteFileState::Empty(op) => {
            let (open_res, close_res) = crate::ready!(cx, *op);
            Transition::Done(open_res.map(|_| ()).and(close_res))
          }
          WriteFileState::EmptySync(op) => {
            let (open_res, fsync_res, close_res) = crate::ready!(cx, *op);
            Transition::Done(open_res.map(|_| ()).and(fsync_res).and(close_res))
          }
          WriteFileState::Write(op) => {
            let (file_res, write_out) = crate::ready!(cx, *op);
            Self::finish_initial(file_res, write_out, None, self.sync)
          }
          WriteFileState::WriteSync(op) => {
            let (file_res, write_out, fsync_res) = crate::ready!(cx, *op);
            Self::finish_initial(
              file_res,
              write_out,
              Some(fsync_res),
              self.sync,
            )
          }
          WriteFileState::WritingTail { file, write } => {
            let out = crate::ready!(cx, *write);
            Self::finish_tail(file.clone(), out, self.sync)
          }
          WriteFileState::Syncing { fsync, .. } => {
            Transition::Done(crate::ready!(cx, *fsync))
          }
        };
        match tr {
          Transition::Next(next) => self.state = next,
          Transition::Done(res) => return Step::Done(res, cx),
        }
      }
    }
  }

  struct PendingDirEntry {
    name: CPath,
    file_type: Option<FileType>,
  }

  struct RemoveDirFrame {
    parent: DirHandle,
    name: CPath,
    dir: DirHandle,
    buf: Option<ReadDirBuf>,
    entries: Vec<PendingDirEntry>,
    dirs: Vec<CPath>,
    eof: bool,
  }

  enum Clearing {
    Stat { name: CPath, stat: ops::Stat },
    Unlink(ops::UnlinkAt),
  }

  impl RemoveDirFrame {
    fn new(
      parent: DirHandle,
      name: CPath,
      dir: DirHandle,
      alloc: AllocHandle,
    ) -> Self {
      Self {
        parent,
        name,
        dir,
        buf: Some(ReadDirBuf::with_capacity_in(
          DEFAULT_REMOVE_DIR_ALL_SCRATCH_BYTES,
          DEFAULT_REMOVE_DIR_ALL_ENTRIES_CAP,
          alloc,
        )),
        entries: Vec::new(),
        dirs: Vec::new(),
        eof: false,
      }
    }

    fn next_read(&mut self) -> ops::ReadDir {
      let buf = self.buf.take().unwrap_or_else(|| unreachable!());
      ops::ReadDir::new(self.dir.as_handle().clone(), buf)
    }

    fn push_entries(&mut self, buf: ReadDirBuf, alloc: AllocHandle) {
      for entry in buf.iter() {
        let name = CPath::new_in(entry.name, alloc.clone())
          .unwrap_or_else(|_| unreachable!("directory entry contains NUL"));
        self.entries.push(PendingDirEntry { name, file_type: entry.file_type });
      }
      self.buf = Some(buf);
    }

    fn start_clearing(&mut self, in_flight: &mut Vec<Clearing>) -> bool {
      let mut started = false;
      while in_flight.len() < REMOVE_DIR_ALL_CONCURRENCY
        && let Some(entry) = self.entries.pop()
      {
        match entry.file_type {
          Some(FileType::Directory) => self.dirs.push(entry.name),
          Some(_) => {
            in_flight.push(Clearing::Unlink(ops::UnlinkAt::new(
              Ok(self.dir.clone()),
              Ok(entry.name),
              UnlinkKind::File,
            )));
            started = true;
          }
          None => {
            let stat = ops::Stat::new(ops::TargetSpec::Path {
              dir: Ok(self.dir.clone()),
              path: Ok(entry.name.clone()),
              follow_symlinks: false,
            });
            in_flight.push(Clearing::Stat { name: entry.name, stat });
            started = true;
          }
        }
      }
      started
    }

    fn poll_clearing(
      &mut self,
      in_flight: &mut Vec<Clearing>,
      cx: &mut Cx<'_>,
    ) -> Result<bool> {
      let mut progressed = false;
      let mut i = 0;
      while let Some(entry) = in_flight.get_mut(i) {
        match entry {
          Clearing::Stat { name, stat } => {
            let Step::Done(res, _) = stat.poll(cx.reborrow()) else {
              i += 1;
              continue;
            };
            let st = res?;
            let entry_name = name.clone();
            if st.is_dir() {
              self.dirs.push(entry_name);
              in_flight.swap_remove(i);
            } else {
              *entry = Clearing::Unlink(ops::UnlinkAt::new(
                Ok(self.dir.clone()),
                Ok(entry_name),
                UnlinkKind::File,
              ));
              i += 1;
            }
            progressed = true;
          }
          Clearing::Unlink(unlink) => {
            let Step::Done(res, _) = unlink.poll(cx.reborrow()) else {
              i += 1;
              continue;
            };
            res?;
            in_flight.swap_remove(i);
            progressed = true;
          }
        }
      }
      Ok(progressed)
    }
  }

  enum RemoveDirAllState {
    Opening {
      parent: Result<DirHandle>,
      name: Result<CPath>,
      open: ops::OpenAt,
    },
    Reading(ops::ReadDir),
    Clearing(Vec<Clearing>),
    Removing(ops::UnlinkAt),
  }

  impl RemoveDirAllState {
    fn opening(parent: Result<DirHandle>, name: Result<CPath>) -> Self {
      let open = open_dir(parent.clone(), name.clone());
      Self::Opening { parent, name, open }
    }
  }

  pub struct RemoveDirAll {
    stack: Vec<RemoveDirFrame>,
    state: RemoveDirAllState,
  }

  impl RemoveDirAll {
    pub(super) fn new(path: Result<CPath>) -> Self {
      Self {
        stack: Vec::new(),
        state: RemoveDirAllState::opening(Ok(DirHandle::cwd()), path),
      }
    }

    fn next_state(&mut self) -> Option<RemoveDirAllState> {
      let frame = self.stack.last_mut()?;
      if !frame.entries.is_empty() {
        return Some(RemoveDirAllState::Clearing(Vec::new()));
      }
      if let Some(name) = frame.dirs.pop() {
        return Some(RemoveDirAllState::opening(
          Ok(frame.dir.clone()),
          Ok(name),
        ));
      }
      if !frame.eof {
        return Some(RemoveDirAllState::Reading(frame.next_read()));
      }
      let frame = self.stack.pop()?;
      Some(RemoveDirAllState::Removing(ops::UnlinkAt::new(
        Ok(frame.parent),
        Ok(frame.name),
        UnlinkKind::Directory,
      )))
    }
  }

  impl OpModel for RemoveDirAll {
    type Item = Result<()>;

    fn poll<'a>(&mut self, mut cx: Cx<'a>) -> Step<'a, Self::Item> {
      loop {
        let next = match &mut self.state {
          RemoveDirAllState::Opening { parent, name, open } => {
            let fd = crate::try_ready!(cx, *open);
            let dir = crate::try_ok!(cx, DirHandle::try_from_handle(&fd));
            let p = crate::try_ok!(cx, parent.clone());
            let n = crate::try_ok!(cx, name.clone());
            let mut frame = RemoveDirFrame::new(p, n, dir, cx.alloc());
            let read = frame.next_read();
            self.stack.push(frame);
            Some(RemoveDirAllState::Reading(read))
          }
          RemoveDirAllState::Reading(read) => {
            let buf = crate::try_ready!(cx, *read);
            if !buf.result.eof {
              assert!(
                buf.result.entries > 0,
                "lio::fs::remove_dir_all made no progress before EOF"
              );
            }
            let frame = self.stack.last_mut().unwrap_or_else(|| unreachable!());
            frame.eof = buf.result.eof;
            frame.push_entries(buf, cx.alloc());
            self.next_state()
          }
          RemoveDirAllState::Clearing(in_flight) => {
            let frame = self.stack.last_mut().unwrap_or_else(|| unreachable!());
            loop {
              let started = frame.start_clearing(in_flight);
              let progressed =
                crate::try_ok!(cx, frame.poll_clearing(in_flight, &mut cx));
              if in_flight.is_empty() && frame.entries.is_empty() {
                break;
              }
              if !started && !progressed {
                return Step::Pending(cx.park());
              }
            }
            self.next_state()
          }
          RemoveDirAllState::Removing(unlink) => {
            crate::try_ready!(cx, *unlink);
            self.next_state()
          }
        };
        match next {
          Some(state) => self.state = state,
          None => return Step::Done(Ok(()), cx),
        }
      }
    }
  }
}

#[inline]
pub fn write<P: AsRef<Path>>(
  path: P,
  contents: impl Into<Vec<u8>>,
) -> Io<ops::WriteFile> {
  Io::new(ops::WriteFile::new(
    path.as_ref().into_cpath(),
    contents.into(),
    false,
  ))
}

#[inline]
pub fn write_sync<P: AsRef<Path>>(
  path: P,
  contents: impl Into<Vec<u8>>,
) -> Io<ops::WriteFile> {
  Io::new(ops::WriteFile::new(
    path.as_ref().into_cpath(),
    contents.into(),
    true,
  ))
}

pub fn read_dir<P: AsRef<Path>>(path: P) -> Io<ops::OpenReadDir> {
  let parent = path.as_ref().to_path_buf();
  let open = open_dir(Ok(DirHandle::cwd()), path.as_ref().into_cpath());
  Io::new(ops::OpenReadDir::new(open, parent))
}

#[inline]
pub fn metadata<P: AsRef<Path>>(path: P) -> Io<api_ops::Stat> {
  crate::api::statat(&DirHandle::cwd(), path.as_ref(), true)
}

#[inline]
pub fn symlink_metadata<P: AsRef<Path>>(path: P) -> Io<api_ops::Stat> {
  crate::api::statat(&DirHandle::cwd(), path.as_ref(), false)
}

pub fn read_link<P: AsRef<Path>>(path: P) -> Io<ops::ReadLink> {
  let cpath = path.as_ref().into_cpath();
  let buf =
    Vec::with_capacity_in(DEFAULT_READ_LINK_BYTES, AllocHandle::global());
  let op = api_ops::ReadlinkAt::new(Ok(DirHandle::cwd()), cpath.clone(), buf);
  Io::new(ops::ReadLink::new(op, cpath))
}

pub fn read<P: AsRef<Path>>(path: P) -> Io<ops::ReadBytes> {
  let open = api_ops::OpenAt::new(
    Ok(DirHandle::cwd()),
    path.as_ref().into_cpath(),
    Ok(OpenFlags::READ),
    FileMode::empty(),
  )
  .os_handle();
  Io::new(ops::ReadBytes::new(open))
}

pub fn read_to_string<P: AsRef<Path>>(path: P) -> Io<ops::ReadToString> {
  Io::new(ops::ReadToString::new(read(path).into_model()))
}

#[inline]
pub fn create_dir(path: impl IntoPath, mode: FileMode) -> Io<api_ops::MkdirAt> {
  crate::api::mkdirat(&DirHandle::cwd(), path, mode)
}

#[inline]
pub fn rename(
  old_path: impl IntoPath,
  new_path: impl IntoPath,
) -> Io<api_ops::RenameAt> {
  crate::api::renameat(&DirHandle::cwd(), old_path, &DirHandle::cwd(), new_path)
}

#[inline]
pub fn remove_file(path: impl IntoPath) -> Io<api_ops::UnlinkAt> {
  crate::api::unlinkat(&DirHandle::cwd(), path, UnlinkKind::File)
}

#[inline]
pub fn remove_dir(path: impl IntoPath) -> Io<api_ops::UnlinkAt> {
  crate::api::unlinkat(&DirHandle::cwd(), path, UnlinkKind::Directory)
}

#[inline]
pub fn remove_dir_all(path: impl IntoPath) -> Io<ops::RemoveDirAll> {
  Io::new(ops::RemoveDirAll::new(path.into_cpath()))
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::Lio;
  use crate::backend::Checked;
  use crate::backend::sys::{CapFlags, Caps, OpMask};
  use crate::backend::testing::ScriptedBackend;
  use crate::handle::AsHandle;

  #[test]
  fn open_options_validation_and_rejection_without_io() {
    let o = OpenOptions::new;
    for bad in [
      o().truncate(true),
      o().read(true).truncate(true),
      o().read(true).create(true),
      o().read(true).create_new(true),
      o().append(true).truncate(true),
      o().write(true).append(true).truncate(true),
    ] {
      assert!(bad.flags().is_err());
    }
    assert_eq!(o().flags(), Ok(OpenFlags::READ));
    assert_eq!(
      o().write(true).create(true).truncate(true).flags(),
      Ok(OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::TRUNCATE)
    );

    let backend = ScriptedBackend::new();
    let lio = Lio::new_with_backend(Checked::new(backend.clone()), 4).unwrap();
    let res = lio.block_on(o().truncate(true).open(c"file")).unwrap();
    assert_eq!(res.unwrap_err().kind(), ErrorKind::InvalidInput);
    assert!(backend.pushed().is_empty());
  }

  #[test]
  fn write_file_short_writes_sync_zero_and_nul_path() {
    let backend = ScriptedBackend::new();
    let lio = Lio::new_with_backend(Checked::new(backend.clone()), 8).unwrap();

    let rx = write_sync("out.bin", b"01234567").with_lio(&lio).send_local();
    assert_eq!(
      backend.op_meta(backend.in_flight()[0]).unwrap().mask,
      OpMask::OPEN_AT
    );
    backend.complete_ok(backend.in_flight()[0], 10);
    lio.try_run().unwrap();
    assert_eq!(
      backend.op_meta(backend.in_flight()[0]).unwrap().mask,
      OpMask::WRITE
    );
    backend.complete_ok(backend.in_flight()[0], 3);
    lio.try_run().unwrap();
    assert_eq!(
      backend.op_meta(backend.in_flight()[0]).unwrap().mask,
      OpMask::WRITE
    );
    backend.complete_ok(backend.in_flight()[0], 5);
    lio.try_run().unwrap();
    assert_eq!(
      backend.op_meta(backend.in_flight()[0]).unwrap().mask,
      OpMask::FSYNC
    );
    backend.complete_ok(backend.in_flight()[0], 0);
    rx.recv().unwrap().unwrap();

    let z_rx = write("out.bin", b"abc").with_lio(&lio).send_local();
    backend.complete_ok(backend.in_flight()[0], 10);
    lio.try_run().unwrap();
    backend.complete_ok(backend.in_flight()[0], 0);
    assert_eq!(z_rx.recv().unwrap().unwrap_err().kind(), ErrorKind::WriteZero);

    let nul = lio.block_on(write("bad\0path", b"x")).unwrap().unwrap_err();
    assert_eq!(nul.reason(), Some(Reason::InteriorNul));
  }

  #[test]
  fn open_options_and_fs_read_request_os_handles_on_fixed_file_backends() {
    let caps =
      Caps { flags: CapFlags::FIXED_FILES, fixed_files: 4, ..Caps::NONE };
    let backend = ScriptedBackend::new().with_caps(caps);
    let lio = Lio::new_with_backend(Checked::new(backend.clone()), 8).unwrap();

    let file_rx = OpenOptions::new()
      .read(true)
      .open("meta.bin")
      .with_lio(&lio)
      .send_local();
    assert_eq!(
      backend.op_meta(backend.in_flight()[0]).unwrap().target_slot,
      None
    );
    backend.complete_ok(backend.in_flight()[0], 7);
    let file = file_rx.recv().unwrap().unwrap();
    assert!(!file.as_handle().is_fixed());

    let read_rx = read("big.bin").with_lio(&lio).send_local();
    assert_eq!(
      backend.op_meta(backend.in_flight()[0]).unwrap().target_slot,
      None
    );
    drop(read_rx);
  }
}
