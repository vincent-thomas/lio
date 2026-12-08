//! High-level filesystem types ([`File`], [`OpenOptions`], [`ReadDir`]) and path helpers.
//!
//! [`File`] wraps a [`Handle`] transparently (OS descriptor or ring-registered
//! fixed slot) and exposes positional `read_at` / `write_at`, metadata,
//! synchronization, and directory traversal helpers (`read_to_string`,
//! `write`, `remove_dir_all`).

use alloc_crate::vec::Vec;
use core::borrow::Borrow;
use core::cmp::Ordering;
use core::fmt;
use core::hash::{Hash, Hasher};
use core::ops::Deref;

use crate::alloc::AllocHandle;
use crate::api::{
  CPath, DirEntryView, FileMode, FileTimeUpdate, FileType, IntoPath, NetAddr,
  OpenFlags, ReadDirBuf, UnlinkKind, ops as api_ops,
};
use crate::buf::{BufResult, IoBuf, IoBufMut, IoBytes, Slice};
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

#[derive(Clone)]
pub struct AllocString(Vec<u8, AllocHandle>);

impl AllocString {
  #[inline]
  pub fn new_in(alloc: AllocHandle) -> Self {
    Self(Vec::new_in(alloc))
  }

  pub fn from_str_in(s: &str, alloc: AllocHandle) -> Self {
    let mut buf = Vec::with_capacity_in(s.len(), alloc);
    buf.extend_from_slice(s.as_bytes());
    Self(buf)
  }

  pub fn from_utf8(bytes: Vec<u8, AllocHandle>) -> Result<Self> {
    match core::str::from_utf8(&bytes) {
      Ok(_) => Ok(Self(bytes)),
      Err(_) => {
        Err(Error::with_reason(ErrorKind::InvalidData, Reason::InvalidUtf8))
      }
    }
  }

  #[inline]
  pub fn as_str(&self) -> &str {
    // SAFETY: `AllocString` constructors validate UTF-8 on entry.
    unsafe { core::str::from_utf8_unchecked(&self.0) }
  }

  #[inline]
  pub fn as_bytes(&self) -> &[u8] {
    &self.0
  }

  #[inline]
  pub fn len(&self) -> usize {
    self.0.len()
  }

  #[inline]
  pub fn is_empty(&self) -> bool {
    self.0.is_empty()
  }

  #[inline]
  pub fn into_bytes(self) -> Vec<u8, AllocHandle> {
    self.0
  }
}

// SAFETY: `Vec<u8, AllocHandle>` keeps its heap allocation at a stable address.
unsafe impl IoBytes for AllocString {
  #[inline]
  fn as_slice(&self) -> &[u8] {
    self.as_bytes()
  }
}

impl IntoPath for &AllocString {
  #[inline]
  fn into_cpath_in(self, alloc: AllocHandle) -> Result<CPath> {
    CPath::new_in(self.as_bytes(), alloc)
  }

  #[inline]
  fn into_unix_net_addr(self) -> Result<NetAddr> {
    NetAddr::unix_checked(self.as_bytes())
  }
}

impl Deref for AllocString {
  type Target = str;

  #[inline]
  fn deref(&self) -> &str {
    self.as_str()
  }
}

impl AsRef<str> for AllocString {
  #[inline]
  fn as_ref(&self) -> &str {
    self.as_str()
  }
}

impl AsRef<[u8]> for AllocString {
  #[inline]
  fn as_ref(&self) -> &[u8] {
    self.as_bytes()
  }
}

impl Borrow<str> for AllocString {
  #[inline]
  fn borrow(&self) -> &str {
    self.as_str()
  }
}

impl fmt::Debug for AllocString {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    fmt::Debug::fmt(self.as_str(), f)
  }
}

impl fmt::Display for AllocString {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    fmt::Display::fmt(self.as_str(), f)
  }
}

impl PartialEq for AllocString {
  #[inline]
  fn eq(&self, other: &Self) -> bool {
    self.as_str() == other.as_str()
  }
}

impl Eq for AllocString {}

impl PartialEq<str> for AllocString {
  #[inline]
  fn eq(&self, other: &str) -> bool {
    self.as_str() == other
  }
}

impl PartialEq<&str> for AllocString {
  #[inline]
  fn eq(&self, other: &&str) -> bool {
    self.as_str() == *other
  }
}

impl PartialEq<alloc_crate::string::String> for AllocString {
  #[inline]
  fn eq(&self, other: &alloc_crate::string::String) -> bool {
    self.as_str() == other.as_str()
  }
}

impl PartialEq<AllocString> for str {
  #[inline]
  fn eq(&self, other: &AllocString) -> bool {
    self == other.as_str()
  }
}

impl PartialEq<AllocString> for &str {
  #[inline]
  fn eq(&self, other: &AllocString) -> bool {
    *self == other.as_str()
  }
}

impl PartialEq<AllocString> for alloc_crate::string::String {
  #[inline]
  fn eq(&self, other: &AllocString) -> bool {
    self.as_str() == other.as_str()
  }
}

impl PartialOrd for AllocString {
  #[inline]
  fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
    Some(self.cmp(other))
  }
}

impl Ord for AllocString {
  #[inline]
  fn cmp(&self, other: &Self) -> Ordering {
    self.as_str().cmp(other.as_str())
  }
}

impl Hash for AllocString {
  #[inline]
  fn hash<H: Hasher>(&self, state: &mut H) {
    self.as_str().hash(state);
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
  pub fn open<P: IntoPath>(path: P) -> Io<ops::OpenDirectory<P>> {
    Io::new(ops::OpenDirectory::new(open_dir_lazy(Ok(DirHandle::cwd()), path)))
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

fn open_dir_lazy<P: IntoPath>(
  parent: Result<DirHandle>,
  path: P,
) -> api_ops::OpenAt<P> {
  api_ops::OpenAt::new_lazy(
    parent,
    path,
    Ok(OpenFlags::READ | OpenFlags::DIRECTORY),
    FileMode::empty(),
  )
}

#[derive(Debug, Clone)]
pub struct DirEntry {
  path: CPath,
  file_name: CPath,
  file_type: Option<FileType>,
  ino: Option<u64>,
}

impl DirEntry {
  fn from_view(
    parent: &CPath,
    view: DirEntryView<'_>,
    alloc: AllocHandle,
  ) -> Result<Self> {
    let file_name = CPath::new_in(view.name, alloc.clone())?;
    let path = parent.join_in(view.name, alloc)?;
    Ok(Self { path, file_name, file_type: view.file_type, ino: view.ino })
  }

  #[inline]
  pub const fn file_name(&self) -> &CPath {
    &self.file_name
  }

  #[inline]
  pub const fn path(&self) -> &CPath {
    &self.path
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
  entries: Vec<Result<DirEntry>, AllocHandle>,
}

impl ReadDir {
  fn new(mut entries: Vec<Result<DirEntry>, AllocHandle>) -> Self {
    entries.reverse();
    Self { entries }
  }
}

impl Iterator for ReadDir {
  type Item = Result<DirEntry>;

  #[inline]
  fn next(&mut self) -> Option<Self::Item> {
    self.entries.pop()
  }

  #[inline]
  fn size_hint(&self) -> (usize, Option<usize>) {
    let len = self.entries.len();
    (len, Some(len))
  }
}

impl ExactSizeIterator for ReadDir {}

#[allow(clippy::struct_excessive_bools)]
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

  pub fn open<P: IntoPath>(self, path: P) -> Io<ops::OpenFile<P>> {
    Io::new(ops::OpenFile::new(
      api_ops::OpenAt::new_lazy(
        Ok(DirHandle::cwd()),
        path,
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

  use super::{
    AllocHandle, AllocString, BufResult, CPath, Chain, Cx, DEFAULT_FILE_MODE,
    DEFAULT_READ_DIR_ENTRIES_CAP, DEFAULT_READ_DIR_SCRATCH_BYTES,
    DEFAULT_READ_LINK_BYTES, DEFAULT_READ_TO_STRING_BYTES,
    DEFAULT_REMOVE_DIR_ALL_ENTRIES_CAP, DEFAULT_REMOVE_DIR_ALL_SCRATCH_BYTES,
    DirEntry, DirHandle, Directory, Error, ErrorKind, File, FileType, Handle,
    IntoPath, Io, IoBytes, OpModel, OpenFlags, READ_TO_STRING_END_BYTES,
    REMOVE_DIR_ALL_CONCURRENCY, ReadDir, ReadDirBuf, Result, Slice, SpareTail,
    Step, Transition, UnlinkKind, Vec, chain, open_dir,
  };
  use crate::api::ops;

  pub struct OpenFile<P = CPath> {
    inner: ops::OpenAt<P>,
  }

  impl<P> OpenFile<P> {
    #[inline]
    pub(super) fn new(inner: ops::OpenAt<P>) -> Self {
      Self { inner }
    }
  }

  impl<P> OpModel for OpenFile<P> {
    type Item = Result<File>;

    #[inline]
    fn poll<'a>(&mut self, mut cx: Cx<'a>) -> Step<'a, Self::Item> {
      let res = crate::ready!(cx, self.inner);
      Step::Done(res.map(File::from), cx)
    }
  }

  pub struct OpenDirectory<P = CPath> {
    inner: ops::OpenAt<P>,
  }

  impl<P> OpenDirectory<P> {
    #[inline]
    pub(super) fn new(inner: ops::OpenAt<P>) -> Self {
      Self { inner }
    }
  }

  impl<P> OpModel for OpenDirectory<P> {
    type Item = Result<Directory>;

    #[inline]
    fn poll<'a>(&mut self, mut cx: Cx<'a>) -> Step<'a, Self::Item> {
      let res = crate::ready!(cx, self.inner);
      Step::Done(res.map(Directory::from), cx)
    }
  }

  crate::op_states! {
    struct OpenReadDirInner[P: IntoPath](OpenReadDirState[P]) -> Result<ReadDir> {
      fields {
        parent: Option<CPath>,
        fd: Option<Handle>,
        entries: Option<Vec<Result<DirEntry>, AllocHandle>>,
      }
      states(this, cx) {
        Init(raw: Option<P>) => {
          let path = raw.take().unwrap_or_else(|| unreachable!());
          let cpath = crate::try_ok!(cx, path.into_cpath_in(cx.alloc()));
          let open = open_dir(Ok(DirHandle::cwd()), Ok(cpath.clone()));
          this.parent = Some(cpath);
          this.entries = Some(Vec::new_in(cx.alloc()));
          Transition::Next(OpenReadDirState::Opening(open))
        }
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
              "fs::read_dir made no progress before EOF"
            );
          }
          let parent = this.parent.as_ref().unwrap_or_else(|| unreachable!());
          let entries = this.entries.as_mut().unwrap_or_else(|| unreachable!());
          let alloc = cx.alloc();
          entries.extend(
            buf.iter().map(|entry| DirEntry::from_view(parent, entry, alloc.clone())),
          );
          if eof {
            let done = this.entries.take().unwrap_or_else(|| unreachable!());
            Transition::Done(Ok(ReadDir::new(done)))
          } else {
            let fd = this.fd.as_ref().unwrap_or_else(|| unreachable!()).clone();
            Transition::Next(OpenReadDirState::Reading(ops::ReadDir::new(fd, buf)))
          }
        }
      }
    }
  }

  pub struct OpenReadDir<P: IntoPath = CPath>(OpenReadDirInner<P>);

  impl<P: IntoPath> OpenReadDir<P> {
    pub(super) fn new(path: P) -> Self {
      Self(OpenReadDirInner::from_parts(
        OpenReadDirState::Init(Some(path)),
        None,
        None,
        None,
      ))
    }
  }

  impl<P: IntoPath> OpModel for OpenReadDir<P> {
    type Item = Result<ReadDir>;

    #[inline]
    fn poll<'a>(&mut self, cx: Cx<'a>) -> Step<'a, Self::Item> {
      self.0.poll(cx)
    }
  }

  crate::op_states! {
    struct ReadLinkInner[P: IntoPath](ReadLinkState[P]) -> Result<CPath> {
      fields {
        path: Option<CPath>,
      }
      states(this, cx) {
        Init(raw: Option<P>) => {
          let raw_path = raw.take().unwrap_or_else(|| unreachable!());
          let cpath = crate::try_ok!(cx, raw_path.into_cpath_in(cx.alloc()));
          let buf = Vec::with_capacity_in(DEFAULT_READ_LINK_BYTES, cx.alloc());
          let op = ops::ReadlinkAt::new(Ok(DirHandle::cwd()), Ok(cpath.clone()), buf);
          this.path = Some(cpath);
          Transition::Next(ReadLinkState::Reading(op))
        }
        Reading(read: ops::ReadlinkAt<Vec<u8, AllocHandle>>) => {
          let (res, buf) = crate::ready!(cx, *read);
          let n = crate::try_ok!(cx, res);
          if n == buf.capacity() {
            let next_len = buf.capacity().saturating_mul(2).max(1);
            assert!(next_len > buf.capacity(), "read_link buffer cannot grow");
            let next_buf = Vec::with_capacity_in(next_len, cx.alloc());
            let cpath = this.path.as_ref().unwrap_or_else(|| unreachable!()).clone();
            let op = ops::ReadlinkAt::new(
              Ok(DirHandle::cwd()),
              Ok(cpath),
              next_buf,
            );
            Transition::Next(ReadLinkState::Reading(op))
          } else {
            Transition::Done(CPath::from_vec(buf))
          }
        }
      }
    }
  }

  pub struct ReadLink<P: IntoPath = CPath>(ReadLinkInner<P>);

  impl<P: IntoPath> ReadLink<P> {
    pub(super) fn new(path: P) -> Self {
      Self(ReadLinkInner::from_parts(ReadLinkState::Init(Some(path)), None))
    }
  }

  impl<P: IntoPath> OpModel for ReadLink<P> {
    type Item = Result<CPath>;

    #[inline]
    fn poll<'a>(&mut self, cx: Cx<'a>) -> Step<'a, Self::Item> {
      self.0.poll(cx)
    }
  }

  crate::op_states! {
    struct ReadBytesInner[P: IntoPath](
      ReadBytesState[P]
    ) -> Result<Vec<u8, AllocHandle>> {
      fields {
        fd: Option<Handle>,
        bytes: Option<Vec<u8, AllocHandle>>,
        sized: bool,
        seekable: bool,
      }
      states(this, cx) {
        Opening(open: ops::OpenAt<P>) => {
          let fd = crate::try_ready!(cx, *open);
          this.fd = Some(fd.clone());
          let buf = Vec::with_capacity_in(DEFAULT_READ_TO_STRING_BYTES, cx.alloc());
          let op = ops::Read::new(fd, SpareTail(buf), Some(0));
          Transition::Next(ReadBytesState::Reading(op))
        }
        Reading(read: ops::Read<SpareTail<AllocHandle>>) => {
          let (res, SpareTail(mut bytes)) = crate::ready!(cx, *read);
          match res {
            Ok(0) => Transition::Done(Ok(bytes)),
            Ok(_) if !this.sized && bytes.len() == bytes.capacity() => {
              this.sized = true;
              this.bytes = Some(bytes);
              let fd = this.fd.as_ref().unwrap_or_else(|| unreachable!()).clone();
              let stat = ops::Stat::from_fd(fd);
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
          let mut bytes = this.bytes.take().unwrap_or_else(|| unreachable!());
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

  pub struct ReadBytes<P: IntoPath = CPath>(ReadBytesInner<P>);

  impl<P: IntoPath> ReadBytes<P> {
    pub(super) fn new(open: ops::OpenAt<P>) -> Self {
      Self(ReadBytesInner::from_parts(
        ReadBytesState::Opening(open),
        None,
        None,
        false,
        true,
      ))
    }
  }

  impl<P: IntoPath> OpModel for ReadBytes<P> {
    type Item = Result<Vec<u8, AllocHandle>>;

    #[inline]
    fn poll<'a>(&mut self, cx: Cx<'a>) -> Step<'a, Self::Item> {
      self.0.poll(cx)
    }
  }

  pub struct ReadToString<P: IntoPath = CPath> {
    inner: ReadBytes<P>,
  }

  impl<P: IntoPath> ReadToString<P> {
    #[inline]
    pub(super) fn new(inner: ReadBytes<P>) -> Self {
      Self { inner }
    }
  }

  impl<P: IntoPath> OpModel for ReadToString<P> {
    type Item = Result<AllocString>;

    fn poll<'a>(&mut self, mut cx: Cx<'a>) -> Step<'a, Self::Item> {
      let bytes = crate::try_ready!(cx, self.inner);
      Step::Done(AllocString::from_utf8(bytes), cx)
    }
  }

  type EmptyChain = Chain<(Io<ops::OpenAt>, Io<ops::Close>)>;

  type EmptySyncChain =
    Chain<(Io<ops::OpenAt>, Io<ops::Fsync>, Io<ops::Close>)>;

  type WriteChain<B> = Chain<(Io<ops::OpenAt>, Io<ops::Write<B>>)>;

  type WriteSyncChain<B> =
    Chain<(Io<ops::OpenAt>, Io<ops::Write<B>>, Io<ops::Fsync>)>;

  pub struct WriteFile<P = CPath, B: IoBytes + 'static = &'static [u8]> {
    state: WriteFileState<P, B>,
    sync: bool,
  }

  #[allow(clippy::large_enum_variant)]
  enum WriteFileState<P, B: IoBytes + 'static> {
    Init(Option<(P, B)>),
    Empty(Io<EmptyChain>),
    EmptySync(Io<EmptySyncChain>),
    Write(Io<WriteChain<B>>),
    WriteSync(Io<WriteSyncChain<B>>),
    WritingTail { file: Handle, write: ops::Write<Slice<B>> },
    Syncing { _file: Handle, fsync: ops::Fsync },
  }

  impl<P: IntoPath, B: IoBytes + 'static> WriteFile<P, B> {
    pub(super) fn new(path: P, contents: B, sync: bool) -> Self {
      Self { state: WriteFileState::Init(Some((path, contents))), sync }
    }

    fn start(
      path: CPath,
      contents: B,
      sync: bool,
      linked_sqes: bool,
      alloc: AllocHandle,
    ) -> WriteFileState<P, B> {
      let flags = OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::TRUNCATE;
      let open =
        crate::api::openat(&DirHandle::cwd(), path, flags, DEFAULT_FILE_MODE);
      let is_empty = contents.as_slice().is_empty();
      match (is_empty, sync && (is_empty || linked_sqes)) {
        (true, false) => {
          WriteFileState::Empty(chain().with_handle_in(alloc, open, |f, c| {
            c.push(crate::api::close(f)).build()
          }))
        }
        (true, true) => WriteFileState::EmptySync(chain().with_handle_in(
          alloc,
          open,
          |f, c| {
            c.push(crate::api::fsync(&f)).push(crate::api::close(f)).build()
          },
        )),
        (false, false) => {
          WriteFileState::Write(chain().with_handle_in(alloc, open, |f, c| {
            c.push(crate::api::write_at(&f, contents, 0)).build()
          }))
        }
        (false, true) => WriteFileState::WriteSync(chain().with_handle_in(
          alloc,
          open,
          |f, c| {
            c.push(crate::api::write_at(&f, contents, 0))
              .push(crate::api::fsync(&f))
              .build()
          },
        )),
      }
    }

    fn finish_initial(
      file_res: Result<Handle>,
      (write_res, buf): BufResult<usize, B>,
      fsync_res: Option<Result<()>>,
      sync: bool,
    ) -> Transition<WriteFileState<P, B>, Result<()>> {
      let file = match file_res {
        Ok(f) => f,
        Err(err) => return Transition::Done(Err(err)),
      };
      let written = match write_res {
        Ok(n) => n,
        Err(err) => return Transition::Done(Err(err)),
      };
      let len = buf.as_slice().len();
      assert!(written <= len, "backend wrote past end of buffer");
      if written == 0 {
        return Transition::Done(Err(Error::write_zero()));
      }
      if written == len {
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
      let write = ops::Write::new(
        file.clone(),
        Slice::new(buf, written, len),
        Some(written as u64),
      );
      Transition::Next(WriteFileState::WritingTail { file, write })
    }

    fn finish_tail(
      file: Handle,
      (res, slice): BufResult<usize, Slice<B>>,
      sync: bool,
    ) -> Transition<WriteFileState<P, B>, Result<()>> {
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

  impl<P: IntoPath, B: IoBytes + 'static> OpModel for WriteFile<P, B> {
    type Item = Result<()>;

    fn poll<'a>(&mut self, mut cx: Cx<'a>) -> Step<'a, Self::Item> {
      loop {
        let tr = match &mut self.state {
          WriteFileState::Init(slot) => {
            let (raw_path, contents) =
              slot.take().unwrap_or_else(|| unreachable!());
            let alloc = cx.alloc();
            match raw_path.into_cpath_in(alloc.clone()) {
              Ok(p) => {
                let linked = cx
                  .caps()
                  .flags
                  .contains(crate::backend::sys::CapFlags::LINKED_SQES);
                Transition::Next(Self::start(
                  p, contents, self.sync, linked, alloc,
                ))
              }
              Err(err) => Transition::Done(Err(err)),
            }
          }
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
    entries: Vec<PendingDirEntry, AllocHandle>,
    dirs: Vec<CPath, AllocHandle>,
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
          alloc.clone(),
        )),
        entries: Vec::new_in(alloc.clone()),
        dirs: Vec::new_in(alloc),
        eof: false,
      }
    }

    fn next_read(&mut self) -> ops::ReadDir {
      let buf = self.buf.take().unwrap_or_else(|| unreachable!());
      ops::ReadDir::new(self.dir.as_handle().clone(), buf)
    }

    fn push_entries(&mut self, buf: ReadDirBuf, alloc: AllocHandle) {
      for entry in &buf {
        let name = CPath::new_in(entry.name, alloc.clone())
          .unwrap_or_else(|_| unreachable!("directory entry contains NUL"));
        self.entries.push(PendingDirEntry { name, file_type: entry.file_type });
      }
      self.buf = Some(buf);
    }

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
      in_flight: &mut Vec<Clearing, AllocHandle>,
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

    fn drive_clearing(
      &mut self,
      in_flight: &mut Vec<Clearing, AllocHandle>,
      cx: &mut Cx<'_>,
    ) -> Result<bool> {
      loop {
        let started = self.start_clearing(in_flight);
        let progressed = self.poll_clearing(in_flight, cx)?;
        if in_flight.is_empty() && self.entries.is_empty() {
          return Ok(true);
        }
        if !started && !progressed {
          return Ok(false);
        }
      }
    }
  }

  enum RemoveDirAllState<P> {
    Init(Option<P>),
    Opening {
      parent: Result<DirHandle>,
      name: Result<CPath>,
      open: ops::OpenAt,
    },
    Reading(ops::ReadDir),
    Clearing(Vec<Clearing, AllocHandle>),
    Removing(ops::UnlinkAt),
  }

  impl<P> RemoveDirAllState<P> {
    fn opening(parent: Result<DirHandle>, name: Result<CPath>) -> Self {
      let open = open_dir(parent.clone(), name.clone());
      Self::Opening { parent, name, open }
    }
  }

  pub struct RemoveDirAll<P = CPath> {
    stack: Option<Vec<RemoveDirFrame, AllocHandle>>,
    state: RemoveDirAllState<P>,
  }

  impl<P: IntoPath> RemoveDirAll<P> {
    pub(super) fn new(path: P) -> Self {
      Self { stack: None, state: RemoveDirAllState::Init(Some(path)) }
    }

    fn stack_mut(&mut self) -> &mut Vec<RemoveDirFrame, AllocHandle> {
      self.stack.as_mut().unwrap_or_else(|| unreachable!())
    }

    fn next_state(
      &mut self,
      alloc: AllocHandle,
    ) -> Option<RemoveDirAllState<P>> {
      let stack = self.stack_mut();
      let frame = stack.last_mut()?;
      if !frame.entries.is_empty() {
        return Some(RemoveDirAllState::Clearing(Vec::new_in(alloc)));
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
      let frame = stack.pop()?;
      Some(RemoveDirAllState::Removing(ops::UnlinkAt::new(
        Ok(frame.parent),
        Ok(frame.name),
        UnlinkKind::Directory,
      )))
    }
  }

  impl<P: IntoPath> OpModel for RemoveDirAll<P> {
    type Item = Result<()>;

    fn poll<'a>(&mut self, mut cx: Cx<'a>) -> Step<'a, Self::Item> {
      loop {
        let alloc = cx.alloc();
        let next = match &mut self.state {
          RemoveDirAllState::Init(slot) => {
            let raw = slot.take().unwrap_or_else(|| unreachable!());
            let cpath = raw.into_cpath_in(alloc.clone());
            self.stack = Some(Vec::new_in(alloc));
            Some(RemoveDirAllState::opening(Ok(DirHandle::cwd()), cpath))
          }
          RemoveDirAllState::Opening { parent, name, open } => {
            let fd = crate::try_ready!(cx, *open);
            let dir = crate::try_ok!(cx, DirHandle::try_from_handle(&fd));
            let p = crate::try_ok!(cx, parent.clone());
            let n = crate::try_ok!(cx, name.clone());
            let mut frame = RemoveDirFrame::new(p, n, dir, cx.alloc());
            let read = frame.next_read();
            self.stack_mut().push(frame);
            Some(RemoveDirAllState::Reading(read))
          }
          RemoveDirAllState::Reading(read) => {
            let buf = crate::try_ready!(cx, *read);
            if !buf.result.eof {
              assert!(
                buf.result.entries > 0,
                "fs::remove_dir_all made no progress before EOF"
              );
            }
            let alloc = cx.alloc();
            let stack = self.stack.as_mut().unwrap_or_else(|| unreachable!());
            let frame = stack.last_mut().unwrap_or_else(|| unreachable!());
            frame.eof = buf.result.eof;
            frame.push_entries(buf, alloc.clone());
            self.next_state(alloc)
          }
          RemoveDirAllState::Clearing(in_flight) => {
            let stack = self.stack.as_mut().unwrap_or_else(|| unreachable!());
            let frame = stack.last_mut().unwrap_or_else(|| unreachable!());
            if !crate::try_ok!(cx, frame.drive_clearing(in_flight, &mut cx)) {
              return Step::Pending(cx.park());
            }
            let alloc = cx.alloc();
            self.next_state(alloc)
          }
          RemoveDirAllState::Removing(unlink) => {
            crate::try_ready!(cx, *unlink);
            let alloc = cx.alloc();
            self.next_state(alloc)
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
pub fn write<P: IntoPath, B: IoBytes + 'static>(
  path: P,
  contents: B,
) -> Io<ops::WriteFile<P, B>> {
  Io::new(ops::WriteFile::new(path, contents, false))
}

#[inline]
pub fn write_sync<P: IntoPath, B: IoBytes + 'static>(
  path: P,
  contents: B,
) -> Io<ops::WriteFile<P, B>> {
  Io::new(ops::WriteFile::new(path, contents, true))
}

#[inline]
pub fn read_dir<P: IntoPath>(path: P) -> Io<ops::OpenReadDir<P>> {
  Io::new(ops::OpenReadDir::new(path))
}

#[inline]
pub fn metadata<P: IntoPath>(path: P) -> Io<api_ops::Stat<P>> {
  crate::api::statat(&DirHandle::cwd(), path, true)
}

#[inline]
pub fn symlink_metadata<P: IntoPath>(path: P) -> Io<api_ops::Stat<P>> {
  crate::api::statat(&DirHandle::cwd(), path, false)
}

#[inline]
pub fn read_link<P: IntoPath>(path: P) -> Io<ops::ReadLink<P>> {
  Io::new(ops::ReadLink::new(path))
}

#[inline]
pub fn read<P: IntoPath>(path: P) -> Io<ops::ReadBytes<P>> {
  let open = api_ops::OpenAt::new_lazy(
    Ok(DirHandle::cwd()),
    path,
    Ok(OpenFlags::READ),
    FileMode::empty(),
  )
  .os_handle();
  Io::new(ops::ReadBytes::new(open))
}

#[inline]
pub fn read_to_string<P: IntoPath>(path: P) -> Io<ops::ReadToString<P>> {
  Io::new(ops::ReadToString::new(read(path).into_model()))
}

#[inline]
pub fn create_dir<P: IntoPath>(
  path: P,
  mode: FileMode,
) -> Io<api_ops::MkdirAt<P>> {
  crate::api::mkdirat(&DirHandle::cwd(), path, mode)
}

#[inline]
pub fn rename<P1: IntoPath, P2: IntoPath>(
  old_path: P1,
  new_path: P2,
) -> Io<api_ops::RenameAt<P1, P2>> {
  crate::api::renameat(&DirHandle::cwd(), old_path, &DirHandle::cwd(), new_path)
}

#[inline]
pub fn remove_file<P: IntoPath>(path: P) -> Io<api_ops::UnlinkAt<P>> {
  crate::api::unlinkat(&DirHandle::cwd(), path, UnlinkKind::File)
}

#[inline]
pub fn remove_dir<P: IntoPath>(path: P) -> Io<api_ops::UnlinkAt<P>> {
  crate::api::unlinkat(&DirHandle::cwd(), path, UnlinkKind::Directory)
}

#[inline]
pub fn remove_dir_all<P: IntoPath>(path: P) -> Io<ops::RemoveDirAll<P>> {
  Io::new(ops::RemoveDirAll::new(path))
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

    let alloc = crate::alloc::test_alloc();
    let backend = ScriptedBackend::new_in(alloc.clone());
    let lio =
      Lio::new_with_allocator(Checked::new(backend.clone()), 4, alloc).unwrap();
    let res = lio.block_on(o().truncate(true).open(c"file")).unwrap();
    assert_eq!(res.unwrap_err().kind(), ErrorKind::InvalidInput);
    assert!(backend.pushed().is_empty());
  }

  #[test]
  fn write_file_short_writes_sync_zero_and_nul_path() {
    let alloc = crate::alloc::test_alloc();
    let backend = ScriptedBackend::new_in(alloc.clone());
    let lio =
      Lio::new_with_allocator(Checked::new(backend.clone()), 8, alloc).unwrap();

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
    let alloc = crate::alloc::test_alloc();
    let caps =
      Caps { flags: CapFlags::FIXED_FILES, fixed_files: 4, ..Caps::NONE };
    let backend = ScriptedBackend::new_in(alloc.clone()).with_caps(caps);
    let lio =
      Lio::new_with_allocator(Checked::new(backend.clone()), 8, alloc).unwrap();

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
