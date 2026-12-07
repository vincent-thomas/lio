//! `wasi:filesystem`, on lio's file operations.

use std::borrow::Cow;
use std::ffi::CStr;
use std::future::Future;
use std::hash::{Hash, Hasher};
use std::pin::Pin;
use std::task::{Context, Poll};

use crate::local::{IoHandle, Local};
use lio::ErrorStdExt;
use lio::api::ops::{OpenAt, ReadDir};
use lio::api::{
  self, CPath, FileMode, FileStat, FileTime, FileTimeUpdate, FileType,
  LinkKind, ReadDirBuf, UnlinkKind,
};
use wasmtime::StoreContextMut;
use wasmtime::component::{
  Access, Accessor, Destination, FutureReader, Resource as Handle,
  StreamProducer, StreamReader, StreamResult, VecBuffer,
};

use crate::bindings::wasi::clocks::system_clock::Instant;
use crate::bindings::wasi::filesystem::preopens;
use crate::bindings::wasi::filesystem::types::{
  self, Advice, DescriptorFlags, DescriptorStat, DescriptorType,
  DirectoryEntry, ErrorCode, Filesize, MetadataHashValue, NewTimestamp,
  OpenFlags, PathFlags,
};
use crate::io::{Op, borrowed_fd, fs_error, lio_fs_error, op};
use crate::stream::{
  ByteReader, ByteWriter, FileSource, ReadFrom, WriteTo, copy_file,
};
use crate::{LioWasi, WasiCtx};

/// An open file or directory.
#[derive(Clone)]
pub struct Descriptor {
  resource: IoHandle,
  /// Whether this is a directory, when opening it said so. Otherwise the
  /// OS is asked the first time it matters, which for a file that is only
  /// read or written is never.
  dir: Option<bool>,
  flags: DescriptorFlags,
}

impl Descriptor {
  pub(crate) fn preopen(resource: IoHandle) -> Self {
    Self {
      resource,
      dir: Some(true),
      flags: DescriptorFlags::READ | DescriptorFlags::MUTATE_DIRECTORY,
    }
  }

  fn is_dir(&self) -> bool {
    self.dir.unwrap_or_else(|| {
      rustix::fs::fstat(borrowed_fd(&self.resource)).is_ok_and(|stat| {
        rustix::fs::FileType::from_raw_mode(stat.st_mode)
          == rustix::fs::FileType::Directory
      })
    })
  }

  /// The directory path operations resolve against.
  fn dir(&self) -> Result<&IoHandle, ErrorCode> {
    if self.is_dir() {
      Ok(&self.resource)
    } else {
      Err(ErrorCode::NotDirectory)
    }
  }

  /// The directory, for an operation that changes its entries.
  fn dir_mut(&self) -> Result<&IoHandle, ErrorCode> {
    let dir = self.dir()?;
    if self.flags.contains(DescriptorFlags::MUTATE_DIRECTORY) {
      Ok(dir)
    } else {
      Err(ErrorCode::NotPermitted)
    }
  }
}

type Fs<T> = wasmtime::Result<Result<T, ErrorCode>>;

/// Waits until every gathered write on this thread is in its file
/// (`crate::gather`), so filesystem calls always see the guest's writes.
#[inline]
async fn settle() {
  if crate::gather::any() {
    crate::gather::settled().await;
  }
}

/// Whether `path` needs no normalization: non-empty, relative, and contains
/// no empty, `.`, or `..` segments.
#[inline]
fn is_clean_path(path: &str) -> bool {
  if !path.contains('/') {
    return !matches!(path, "." | "..");
  }
  path.split('/').all(|part| !matches!(part, "" | "." | ".."))
}

/// Validates and resolves `path` without allocating when it is already clean.
///
/// Every `..` is resolved here, against the names before it, and none
/// reaches the system. There, one that follows a symbolic link steps out of
/// wherever the link leads: with a link to `.`, `link/..` is the parent of
/// the directory itself.
fn resolve_path(path: &str) -> Result<Cow<'_, str>, ErrorCode> {
  if path.is_empty() {
    return Err(ErrorCode::NoEntry);
  }
  if path.starts_with('/') {
    return Err(ErrorCode::NotPermitted);
  }
  if is_clean_path(path) {
    if path.as_bytes().contains(&0) {
      return Err(ErrorCode::Invalid);
    }
    return Ok(Cow::Borrowed(path));
  }
  let mut names: Vec<&str> = Vec::new();
  for part in path.split('/') {
    match part {
      "" | "." => {}
      ".." => {
        names.pop().ok_or(ErrorCode::NotPermitted)?;
      }
      name => names.push(name),
    }
  }
  let resolved =
    if names.is_empty() { String::from(".") } else { names.join("/") };
  if resolved.as_bytes().contains(&0) {
    return Err(ErrorCode::Invalid);
  }
  Ok(Cow::Owned(resolved))
}

/// A guest path as the C string lio takes, refused if it could leave the
/// directory it is relative to.
fn path(path: String) -> Result<CPath, ErrorCode> {
  let resolved = resolve_path(&path)?;
  CPath::new_in(resolved.as_bytes(), lio::alloc::global())
    .map_err(|_| ErrorCode::Invalid)
}

/// The text a symbolic link a guest makes may store: relative, and with no
/// `..`. The system resolves it, wherever the link is followed from, so
/// one with a `..` could leave the directory by way of another link.
fn link_target(target: String) -> Result<CPath, ErrorCode> {
  if target.is_empty() {
    return Err(ErrorCode::NoEntry);
  }
  if target.starts_with('/') || target.split('/').any(|part| part == "..") {
    return Err(ErrorCode::NotPermitted);
  }
  CPath::new_in(target.as_bytes(), lio::alloc::global())
    .map_err(|_| ErrorCode::Invalid)
}

fn mode(octal: u32) -> FileMode {
  match FileMode::from_octal(octal) {
    Some(mode) => mode,
    None => unreachable!("{octal:o} is permission bits only"),
  }
}

fn kind(file_type: FileType) -> DescriptorType {
  match file_type {
    FileType::File => DescriptorType::RegularFile,
    FileType::Directory => DescriptorType::Directory,
    FileType::Symlink => DescriptorType::SymbolicLink,
    FileType::BlockDevice => DescriptorType::BlockDevice,
    FileType::CharDevice => DescriptorType::CharacterDevice,
    FileType::Fifo => DescriptorType::Fifo,
    FileType::Socket => DescriptorType::Socket,
    FileType::Unknown => DescriptorType::Other(None),
  }
}

fn to_instant(time: Option<FileTime>) -> Option<Instant> {
  time.map(|t| Instant { seconds: t.secs, nanoseconds: t.nanos })
}

fn stat(stat: FileStat) -> DescriptorStat {
  DescriptorStat {
    type_: kind(stat.file_type),
    link_count: stat.nlink,
    size: stat.size,
    data_access_timestamp: to_instant(stat.accessed),
    data_modification_timestamp: to_instant(stat.modified),
    status_change_timestamp: to_instant(stat.changed),
  }
}

fn file_time_update(time: NewTimestamp) -> Result<FileTimeUpdate, ErrorCode> {
  Ok(match time {
    NewTimestamp::NoChange => FileTimeUpdate::Omit,
    NewTimestamp::Now => FileTimeUpdate::Now,
    NewTimestamp::Timestamp(at) => FileTimeUpdate::At(
      FileTime::new(at.seconds, at.nanoseconds).ok_or(ErrorCode::Invalid)?,
    ),
  })
}

fn hash(stat: &FileStat) -> MetadataHashValue {
  let part = |salt: u8| {
    let mut hasher = std::hash::DefaultHasher::new();
    salt.hash(&mut hasher);
    stat.dev.hash(&mut hasher);
    stat.ino.hash(&mut hasher);
    stat.size.hash(&mut hasher);
    stat.modified.hash(&mut hasher);
    hasher.finish()
  };
  MetadataHashValue { lower: part(0), upper: part(1) }
}

fn nothing(_: &IoHandle) {}

// ─────────────────────────────── directories ────────────────────────────────

/// Entries asked of the OS per read, and the bytes their names may take.
const ENTRIES: usize = 1024;
const NAME_BYTES: usize = 64 * 1024;

enum Listing {
  /// Opening the directory again, so that the listing has a position of its
  /// own.
  Opening(Op<OpenAt<&'static CStr>>),
  Idle(IoHandle, ReadDirBuf),
  Reading(IoHandle, Op<ReadDir>),
  Ended,
}

/// The host end of a directory's `stream<directory-entry>`.
struct DirReader {
  listing: Listing,
  status: Option<crate::status::Sender<ErrorCode>>,
}

impl DirReader {
  fn end(&mut self, how: Result<(), ErrorCode>) {
    if let Some(status) = self.status.take() {
      status.send(how);
    }
  }

  /// Parses a batch into entries. Returns the entries and whether the listing
  /// is over.
  fn take(
    &mut self,
    batch: &ReadDirBuf,
  ) -> Result<(Vec<DirectoryEntry>, bool), ErrorCode> {
    let mut entries = Vec::with_capacity(batch.result.entries);
    let mut seen = 0;
    for entry in batch.iter() {
      seen += 1;
      if entry.name == b"." || entry.name == b".." {
        continue;
      }
      let Ok(name) = std::str::from_utf8(entry.name) else {
        return Err(ErrorCode::IllegalByteSequence);
      };
      entries.push(DirectoryEntry {
        type_: entry.file_type.map_or(DescriptorType::Other(None), kind),
        name: name.to_owned(),
      });
    }
    Ok((entries, batch.result.eof || seen == 0))
  }
}

impl Drop for DirReader {
  fn drop(&mut self) {
    self.end(Ok(()));
  }
}

impl<D> StreamProducer<D> for DirReader {
  type Item = DirectoryEntry;
  type Buffer = VecBuffer<DirectoryEntry>;

  fn poll_produce<'a>(
    self: Pin<&mut Self>,
    cx: &mut Context<'_>,
    mut store: StoreContextMut<'a, D>,
    mut dst: Destination<'a, Self::Item, Self::Buffer>,
    finish: bool,
  ) -> Poll<wasmtime::Result<StreamResult>> {
    let me = self.get_mut();
    let wanted = dst.remaining(&mut store)?;
    // A read of nothing asks whether there is more: not once the listing
    // is over.
    if wanted == Some(0) {
      let over = matches!(me.listing, Listing::Ended);
      return Poll::Ready(Ok(if over {
        StreamResult::Dropped
      } else {
        StreamResult::Completed
      }));
    }
    let waiting = |finish: bool| {
      if finish {
        Poll::Ready(Ok(StreamResult::Cancelled))
      } else {
        Poll::Pending
      }
    };
    loop {
      match std::mem::replace(&mut me.listing, Listing::Ended) {
        Listing::Ended => return Poll::Ready(Ok(StreamResult::Dropped)),
        Listing::Opening(mut open) => match Pin::new(&mut open).poll(cx) {
          Poll::Pending => {
            me.listing = Listing::Opening(open);
            return waiting(finish);
          }
          Poll::Ready(Ok(dir)) => {
            let buf = ReadDirBuf::with_capacity_in(
              NAME_BYTES,
              ENTRIES,
              lio::alloc::global(),
            );
            me.listing = Listing::Idle(Local::new(dir), buf);
          }
          Poll::Ready(Err(error)) => me.end(Err(lio_fs_error(error))),
        },
        Listing::Idle(dir, buf) => {
          let read = op(api::readdir(&dir, buf));
          me.listing = Listing::Reading(dir, read);
        }
        Listing::Reading(dir, mut read) => match Pin::new(&mut read).poll(cx) {
          Poll::Pending => {
            me.listing = Listing::Reading(dir, read);
            return waiting(finish);
          }
          Poll::Ready(Ok(batch)) => match me.take(&batch) {
            Ok((entries, done)) => {
              if done {
                me.end(Ok(()));
              } else {
                me.listing = Listing::Idle(dir, batch);
              }
              if !entries.is_empty() {
                dst.set_buffer(entries.into());
                return Poll::Ready(Ok(StreamResult::Completed));
              }
            }
            Err(error) => {
              me.end(Err(error));
            }
          },
          Poll::Ready(Err(error)) => me.end(Err(lio_fs_error(error))),
        },
      }
    }
  }
}

// ─────────────────────────────── the interface ──────────────────────────────

impl types::Host for WasiCtx {}

impl types::HostDescriptor for WasiCtx {
  fn drop(&mut self, rep: Handle<Descriptor>) -> wasmtime::Result<()> {
    self.table.delete(rep)?;
    Ok(())
  }
}

impl preopens::Host for WasiCtx {
  fn get_directories(
    &mut self,
  ) -> wasmtime::Result<Vec<(Handle<Descriptor>, String)>> {
    let mut directories = Vec::with_capacity(self.preopens.len());
    for (descriptor, name) in &self.preopens {
      directories.push((self.table.push(descriptor.clone())?, name.clone()));
    }
    Ok(directories)
  }
}

impl<T: Send + 'static> types::HostDescriptorWithStore<T> for LioWasi {
  fn read_via_stream(
    mut host: Access<T, Self>,
    fd: Handle<Descriptor>,
    offset: Filesize,
  ) -> wasmtime::Result<(StreamReader<u8>, FutureReader<Result<(), ErrorCode>>)>
  {
    let descriptor = host.get().table.get(&fd)?.clone();
    // Reading a directory fails with `is-directory` in the stream's status.
    let readable = descriptor.flags.contains(DescriptorFlags::READ);
    let from = ReadFrom::File(descriptor.resource, offset);
    let lending = host.get().lending.clone();
    let (mut reader, status) =
      ByteReader::new(from, fs_error, nothing, lending);
    // The system opened it for reading whether or not the guest asked to
    // read it, so the guest's own flags are what say.
    if !readable {
      reader.end(Err(ErrorCode::NotPermitted));
    }
    Ok((
      StreamReader::new(&mut host, reader)?,
      FutureReader::new(&mut host, status)?,
    ))
  }

  fn write_via_stream(
    mut host: Access<T, Self>,
    fd: Handle<Descriptor>,
    data: StreamReader<u8>,
    offset: Filesize,
  ) -> wasmtime::Result<FutureReader<Result<(), ErrorCode>>> {
    let descriptor = host.get().table.get(&fd)?;
    let writable = descriptor.flags.contains(DescriptorFlags::WRITE);
    let resource = descriptor.resource.clone();
    if writable && !crate::gather::any() {
      match data.try_into::<FileSource<ErrorCode>>(&mut host) {
        Ok(source) => {
          let (status, active) = copy_file(source, resource, offset);
          if let Some(active) = active {
            let copies = &mut host.get().copies;
            copies.retain(|copy| !copy.is_done());
            copies.push(active);
          }
          return FutureReader::new(&mut host, status);
        }
        Err(data) => {
          return write(host, resource, writable, data, |file| {
            WriteTo::File(file, offset)
          });
        }
      }
    }
    write(host, resource, writable, data, |file| WriteTo::File(file, offset))
  }

  fn append_via_stream(
    mut host: Access<T, Self>,
    fd: Handle<Descriptor>,
    data: StreamReader<u8>,
  ) -> wasmtime::Result<FutureReader<Result<(), ErrorCode>>> {
    let descriptor = host.get().table.get(&fd)?;
    let writable = descriptor.flags.contains(DescriptorFlags::WRITE);
    let resource = descriptor.resource.clone();
    write(host, resource, writable, data, WriteTo::Append)
  }

  async fn advise(
    accessor: &Accessor<T, Self>,
    fd: Handle<Descriptor>,
    _offset: Filesize,
    _length: Filesize,
    _advice: Advice,
  ) -> Fs<()> {
    // Advice changes no result, and lio has no operation for it.
    settle().await;
    accessor.with(|mut store| {
      let descriptor = store.get().table.get(&fd)?;
      Ok(if descriptor.is_dir() {
        Err(ErrorCode::BadDescriptor)
      } else {
        Ok(())
      })
    })
  }

  async fn sync_data(
    accessor: &Accessor<T, Self>,
    fd: Handle<Descriptor>,
  ) -> Fs<()> {
    settle().await;
    let sync = accessor.with(|mut store| {
      Ok::<_, wasmtime::Error>(op(api::fdatasync(
        &store.get().table.get(&fd)?.resource,
      )))
    })?;
    Ok(sync.await.map_err(lio_fs_error))
  }

  async fn get_flags(
    accessor: &Accessor<T, Self>,
    fd: Handle<Descriptor>,
  ) -> Fs<DescriptorFlags> {
    settle().await;
    accessor.with(|mut store| Ok(Ok(store.get().table.get(&fd)?.flags)))
  }

  async fn get_type(
    accessor: &Accessor<T, Self>,
    fd: Handle<Descriptor>,
  ) -> Fs<DescriptorType> {
    settle().await;
    let stat = accessor.with(|mut store| {
      Ok::<_, wasmtime::Error>(op(api::fstat(
        &store.get().table.get(&fd)?.resource,
      )))
    })?;
    Ok(stat.await.map(|stat| kind(stat.file_type)).map_err(lio_fs_error))
  }

  async fn set_size(
    accessor: &Accessor<T, Self>,
    fd: Handle<Descriptor>,
    size: Filesize,
  ) -> Fs<()> {
    settle().await;
    let trunc = accessor.with(|mut store| {
      let descriptor = store.get().table.get(&fd)?;
      Ok::<_, wasmtime::Error>((|| {
        if descriptor.is_dir() {
          return Err(ErrorCode::BadDescriptor);
        }
        if !descriptor.flags.contains(DescriptorFlags::WRITE) {
          return Err(ErrorCode::NotPermitted);
        }
        Ok(op(api::ftruncate(&descriptor.resource, size)))
      })())
    })?;
    match trunc {
      Ok(trunc) => Ok(trunc.await.map_err(lio_fs_error)),
      Err(error) => Ok(Err(error)),
    }
  }

  async fn set_times(
    accessor: &Accessor<T, Self>,
    fd: Handle<Descriptor>,
    access: NewTimestamp,
    modification: NewTimestamp,
  ) -> Fs<()> {
    settle().await;
    let times = accessor.with(|mut store| {
      let descriptor = store.get().table.get(&fd)?;
      Ok::<_, wasmtime::Error>((|| {
        // The system lets a file's owner set its times through any descriptor.
        // Here it takes the right to change what the descriptor names.
        let may = if descriptor.is_dir() {
          DescriptorFlags::MUTATE_DIRECTORY
        } else {
          DescriptorFlags::WRITE
        };
        if !descriptor.flags.contains(may) {
          return Err(ErrorCode::NotPermitted);
        }
        let access = file_time_update(access)?;
        let modification = file_time_update(modification)?;
        Ok(op(api::futimens(&descriptor.resource, access, modification)))
      })())
    })?;
    match times {
      Ok(times) => Ok(times.await.map_err(lio_fs_error)),
      Err(error) => Ok(Err(error)),
    }
  }

  fn read_directory(
    mut host: Access<T, Self>,
    fd: Handle<Descriptor>,
  ) -> wasmtime::Result<(
    StreamReader<DirectoryEntry>,
    FutureReader<Result<(), ErrorCode>>,
  )> {
    let (status, ended) = crate::status::channel();
    let mut reader =
      DirReader { listing: Listing::Ended, status: Some(status) };
    {
      let descriptor = host.get().table.get(&fd)?;
      match descriptor.dir() {
        // As for a file: the guest's flags say whether it may be read.
        Ok(_) if !descriptor.flags.contains(DescriptorFlags::READ) => {
          reader.end(Err(ErrorCode::NotPermitted));
        }
        Ok(dir) => {
          let flags = api::OpenFlags::READ | api::OpenFlags::DIRECTORY;
          reader.listing =
            Listing::Opening(op(api::openat(dir, c".", flags, mode(0))));
        }
        Err(error) => reader.end(Err(error)),
      }
    }
    Ok((
      StreamReader::new(&mut host, reader)?,
      FutureReader::new(&mut host, ended)?,
    ))
  }

  async fn sync(
    accessor: &Accessor<T, Self>,
    fd: Handle<Descriptor>,
  ) -> Fs<()> {
    settle().await;
    let sync = accessor.with(|mut store| {
      Ok::<_, wasmtime::Error>(op(api::fsync(
        &store.get().table.get(&fd)?.resource,
      )))
    })?;
    Ok(sync.await.map_err(lio_fs_error))
  }

  async fn create_directory_at(
    accessor: &Accessor<T, Self>,
    fd: Handle<Descriptor>,
    at: String,
  ) -> Fs<()> {
    settle().await;
    let mkdir = accessor.with(|mut store| {
      let descriptor = store.get().table.get(&fd)?;
      Ok::<_, wasmtime::Error>((|| {
        let dir = descriptor.dir_mut()?;
        Ok(op(api::mkdirat(dir, path(at)?, mode(0o777))))
      })())
    })?;
    match mkdir {
      Ok(mkdir) => Ok(mkdir.await.map_err(lio_fs_error)),
      Err(error) => Ok(Err(error)),
    }
  }

  async fn stat(
    accessor: &Accessor<T, Self>,
    fd: Handle<Descriptor>,
  ) -> Fs<DescriptorStat> {
    settle().await;
    let query = accessor.with(|mut store| {
      Ok::<_, wasmtime::Error>(op(api::fstat(
        &store.get().table.get(&fd)?.resource,
      )))
    })?;
    Ok(query.await.map(stat).map_err(lio_fs_error))
  }

  async fn stat_at(
    accessor: &Accessor<T, Self>,
    fd: Handle<Descriptor>,
    path_flags: PathFlags,
    at: String,
  ) -> Fs<DescriptorStat> {
    settle().await;
    let query = accessor.with(|mut store| {
      let descriptor = store.get().table.get(&fd)?;
      Ok::<_, wasmtime::Error>((|| {
        let dir = descriptor.dir()?;
        let at = path(at)?;
        let follow = path_flags.contains(PathFlags::SYMLINK_FOLLOW);
        Ok(op(api::statat(dir, at, follow)))
      })())
    })?;
    match query {
      Ok(query) => Ok(query.await.map(stat).map_err(lio_fs_error)),
      Err(error) => Ok(Err(error)),
    }
  }

  async fn set_times_at(
    accessor: &Accessor<T, Self>,
    fd: Handle<Descriptor>,
    path_flags: PathFlags,
    at: String,
    access: NewTimestamp,
    modification: NewTimestamp,
  ) -> Fs<()> {
    settle().await;
    let times = accessor.with(|mut store| {
      let descriptor = store.get().table.get(&fd)?;
      Ok::<_, wasmtime::Error>((|| {
        let dir = descriptor.dir_mut()?;
        let access = file_time_update(access)?;
        let modification = file_time_update(modification)?;
        let at = path(at)?;
        let follow = path_flags.contains(PathFlags::SYMLINK_FOLLOW);
        Ok(op(api::utimensat(dir, at, access, modification, follow)))
      })())
    })?;
    match times {
      Ok(times) => Ok(times.await.map_err(lio_fs_error)),
      Err(error) => Ok(Err(error)),
    }
  }

  async fn link_at(
    accessor: &Accessor<T, Self>,
    fd: Handle<Descriptor>,
    old_path_flags: PathFlags,
    old_path: String,
    new_fd: Handle<Descriptor>,
    new_path: String,
  ) -> Fs<()> {
    settle().await;
    let link = accessor.with(|mut store| {
      let table = &store.get().table;
      let old = table.get(&fd)?;
      let new = table.get(&new_fd)?;
      Ok::<_, wasmtime::Error>((|| {
        if old_path_flags.contains(PathFlags::SYMLINK_FOLLOW) {
          return Err(ErrorCode::Invalid);
        }
        Ok(op(api::linkat(
          old.dir_mut()?,
          path(old_path)?,
          new.dir_mut()?,
          path(new_path)?,
          LinkKind::Hard,
        )))
      })())
    })?;
    match link {
      Ok(link) => Ok(link.await.map_err(lio_fs_error)),
      Err(error) => Ok(Err(error)),
    }
  }

  async fn open_at(
    accessor: &Accessor<T, Self>,
    fd: Handle<Descriptor>,
    path_flags: PathFlags,
    at: String,
    open_flags: OpenFlags,
    flags: DescriptorFlags,
  ) -> Fs<Handle<Descriptor>> {
    settle().await;
    let directory = open_flags.contains(OpenFlags::DIRECTORY);
    let open = accessor.with(|mut store| {
      let parent = store.get().table.get(&fd)?;
      Ok::<_, wasmtime::Error>((|| {
        let dir = parent.dir()?;
        let at = path(at)?;
        let writes = flags.contains(DescriptorFlags::WRITE) && !directory;
        let changes = writes
          || open_flags.intersects(OpenFlags::CREATE | OpenFlags::TRUNCATE);
        // A directory is made with `create-directory-at`. The system's own
        // `open` would make a file of that name, or refuse.
        if directory
          && open_flags.intersects(
            OpenFlags::CREATE | OpenFlags::EXCLUSIVE | OpenFlags::TRUNCATE,
          )
        {
          return Err(ErrorCode::Invalid);
        }
        // The right to change a directory's entries comes from its parent:
        // a descriptor cannot have it if the one it was opened from did not.
        let mutates = flags.contains(DescriptorFlags::MUTATE_DIRECTORY);
        if (changes || mutates)
          && !parent.flags.contains(DescriptorFlags::MUTATE_DIRECTORY)
        {
          return Err(ErrorCode::NotPermitted);
        }

        let mut how = api::OpenFlags::empty();
        if flags.contains(DescriptorFlags::READ) || !writes {
          how |= api::OpenFlags::READ;
        }
        // A file that is created or cut short is opened for writing whatever
        // the guest asked: the system does neither through a descriptor that
        // only reads. What the guest may do with it is in its own flags.
        if changes {
          how |= api::OpenFlags::WRITE;
        }
        if directory {
          how |= api::OpenFlags::DIRECTORY;
        }
        if open_flags.contains(OpenFlags::CREATE) {
          how |= api::OpenFlags::CREATE;
        }
        if open_flags.contains(OpenFlags::EXCLUSIVE) {
          how |= api::OpenFlags::EXCLUSIVE;
        }
        if open_flags.contains(OpenFlags::TRUNCATE) {
          how |= api::OpenFlags::TRUNCATE;
        }

        if !path_flags.contains(PathFlags::SYMLINK_FOLLOW) {
          how |= api::OpenFlags::NOFOLLOW;
        }
        Ok(op(api::openat(dir, at, how, mode(0o666)).os_handle()))
      })())
    })?;
    let open = match open {
      Ok(open) => open,
      Err(error) => return Ok(Err(error)),
    };
    match open.await {
      Ok(resource) => {
        let descriptor = Descriptor {
          resource: Local::new(resource),
          dir: directory.then_some(true),
          flags,
        };
        let handle =
          accessor.with(|mut store| store.get().table.push(descriptor))?;
        Ok(Ok(handle))
      }
      Err(error) => Ok(Err(lio_fs_error(error))),
    }
  }

  async fn readlink_at(
    accessor: &Accessor<T, Self>,
    fd: Handle<Descriptor>,
    at: String,
  ) -> Fs<String> {
    settle().await;
    let readlink = accessor.with(|mut store| {
      let descriptor = store.get().table.get(&fd)?;
      Ok::<_, wasmtime::Error>((|| {
        let buf = Vec::with_capacity(4096);
        Ok(op(api::readlinkat(descriptor.dir()?, path(at)?, buf)))
      })())
    })?;
    let readlink = match readlink {
      Ok(readlink) => readlink,
      Err(error) => return Ok(Err(error)),
    };
    let (result, buf) = readlink.await;
    Ok(result.map_err(lio_fs_error).and_then(|_| {
      String::from_utf8(buf).map_err(|_| ErrorCode::IllegalByteSequence)
    }))
  }

  async fn remove_directory_at(
    accessor: &Accessor<T, Self>,
    fd: Handle<Descriptor>,
    at: String,
  ) -> Fs<()> {
    settle().await;
    let unlink = accessor.with(|mut store| {
      let descriptor = store.get().table.get(&fd)?;
      Ok::<_, wasmtime::Error>((|| {
        let dir = descriptor.dir_mut()?;
        Ok(op(api::unlinkat(dir, path(at)?, UnlinkKind::Directory)))
      })())
    })?;
    match unlink {
      Ok(unlink) => Ok(unlink.await.map_err(lio_fs_error)),
      Err(error) => Ok(Err(error)),
    }
  }

  async fn rename_at(
    accessor: &Accessor<T, Self>,
    fd: Handle<Descriptor>,
    old_path: String,
    new_fd: Handle<Descriptor>,
    new_path: String,
  ) -> Fs<()> {
    settle().await;
    let rename = accessor.with(|mut store| {
      let table = &store.get().table;
      let old = table.get(&fd)?;
      let new = table.get(&new_fd)?;
      Ok::<_, wasmtime::Error>((|| {
        Ok(op(api::renameat(
          old.dir_mut()?,
          path(old_path)?,
          new.dir_mut()?,
          path(new_path)?,
        )))
      })())
    })?;
    match rename {
      Ok(rename) => Ok(rename.await.map_err(lio_fs_error)),
      Err(error) => Ok(Err(error)),
    }
  }

  async fn symlink_at(
    accessor: &Accessor<T, Self>,
    fd: Handle<Descriptor>,
    old_path: String,
    new_path: String,
  ) -> Fs<()> {
    settle().await;
    let link = accessor.with(|mut store| {
      let descriptor = store.get().table.get(&fd)?;
      Ok::<_, wasmtime::Error>((|| {
        let dir = descriptor.dir_mut()?;
        // The target is text the link stores, which the system resolves.
        Ok(op(api::linkat(
          dir,
          link_target(old_path)?,
          dir,
          path(new_path)?,
          LinkKind::Soft,
        )))
      })())
    })?;
    match link {
      Ok(link) => Ok(link.await.map_err(lio_fs_error)),
      Err(error) => Ok(Err(error)),
    }
  }

  async fn unlink_file_at(
    accessor: &Accessor<T, Self>,
    fd: Handle<Descriptor>,
    at: String,
  ) -> Fs<()> {
    settle().await;
    let unlink = accessor.with(|mut store| {
      let descriptor = store.get().table.get(&fd)?;
      Ok::<_, wasmtime::Error>((|| {
        let dir = descriptor.dir_mut()?;
        Ok(op(api::unlinkat(dir, path(at)?, UnlinkKind::File)))
      })())
    })?;
    match unlink {
      Ok(unlink) => Ok(unlink.await.map_err(lio_fs_error)),
      Err(error) => Ok(Err(error)),
    }
  }

  async fn is_same_object(
    accessor: &Accessor<T, Self>,
    fd: Handle<Descriptor>,
    other: Handle<Descriptor>,
  ) -> wasmtime::Result<bool> {
    settle().await;
    let both = accessor.with(|mut store| {
      let table = &store.get().table;
      let a = table.get(&fd)?;
      let b = table.get(&other)?;
      Ok::<_, wasmtime::Error>(op(lio::join!(
        api::fstat(&a.resource),
        api::fstat(&b.resource),
      )))
    })?;
    let (a, b) = both.await;
    let (a, b) = (
      a.map_err(ErrorStdExt::into_io_error)?,
      b.map_err(ErrorStdExt::into_io_error)?,
    );
    Ok(a.dev.is_some() && a.dev == b.dev && a.ino.is_some() && a.ino == b.ino)
  }

  async fn metadata_hash(
    accessor: &Accessor<T, Self>,
    fd: Handle<Descriptor>,
  ) -> Fs<MetadataHashValue> {
    settle().await;
    let query = accessor.with(|mut store| {
      Ok::<_, wasmtime::Error>(op(api::fstat(
        &store.get().table.get(&fd)?.resource,
      )))
    })?;
    Ok(query.await.map(|s| hash(&s)).map_err(lio_fs_error))
  }

  async fn metadata_hash_at(
    accessor: &Accessor<T, Self>,
    fd: Handle<Descriptor>,
    path_flags: PathFlags,
    at: String,
  ) -> Fs<MetadataHashValue> {
    settle().await;
    let query = accessor.with(|mut store| {
      let descriptor = store.get().table.get(&fd)?;
      Ok::<_, wasmtime::Error>((|| {
        let dir = descriptor.dir()?;
        let at = path(at)?;
        let follow = path_flags.contains(PathFlags::SYMLINK_FOLLOW);
        Ok(op(api::statat(dir, at, follow)))
      })())
    })?;
    match query {
      Ok(query) => Ok(query.await.map(|s| hash(&s)).map_err(lio_fs_error)),
      Err(error) => Ok(Err(error)),
    }
  }
}

/// Pipes the guest's stream into a file.
fn write<T: Send + 'static>(
  mut host: Access<T, LioWasi>,
  resource: IoHandle,
  writable: bool,
  data: StreamReader<u8>,
  to: impl FnOnce(IoHandle) -> WriteTo,
) -> wasmtime::Result<FutureReader<Result<(), ErrorCode>>> {
  let lending = host.get().lending.clone();
  let (mut writer, status) =
    ByteWriter::new(to(resource), fs_error, nothing, lending);
  // The system may have opened it for writing for its own reasons (to
  // create it, or to cut it short), so the guest's own flags are what say.
  if !writable {
    writer.end(Err(ErrorCode::NotPermitted));
  }
  data.pipe(&mut host, writer)?;
  FutureReader::new(&mut host, status)
}

#[cfg(test)]
mod tests {
  use super::*;

  fn resolved(guest: &str) -> Option<String> {
    path(guest.to_owned()).ok().map(|path| path.to_str().unwrap().to_owned())
  }

  #[test]
  fn no_parent_step_reaches_the_system() {
    assert_eq!(resolved("a/b").as_deref(), Some("a/b"));
    assert_eq!(resolved("./a//b/").as_deref(), Some("a/b"));
    assert_eq!(resolved("a/../b").as_deref(), Some("b"));
    // A link named `a` that leads to `.` would make `a/..` the parent of
    // the directory itself.
    assert_eq!(resolved("a/..").as_deref(), Some("."));
    assert_eq!(resolved("a/b/../..").as_deref(), Some("."));
  }

  #[test]
  fn a_path_that_leaves_its_directory_is_refused() {
    for leaves in ["..", "a/../..", "../a", "/a", "/"] {
      assert!(
        matches!(path(leaves.to_owned()), Err(ErrorCode::NotPermitted)),
        "{leaves}"
      );
    }
    assert!(matches!(path(String::new()), Err(ErrorCode::NoEntry)));
  }

  #[test]
  fn a_link_a_guest_makes_stores_no_parent_step() {
    assert!(link_target(String::from(".")).is_ok());
    assert!(link_target(String::from("a/b")).is_ok());
    for leaves in ["..", "a/..", "a/../b", "/etc"] {
      assert!(
        matches!(link_target(leaves.to_owned()), Err(ErrorCode::NotPermitted)),
        "{leaves}"
      );
    }
    assert!(matches!(link_target(String::new()), Err(ErrorCode::NoEntry)));
    assert!(matches!(
      link_target(String::from("a\0b")),
      Err(ErrorCode::Invalid)
    ));
  }

  #[test]
  fn clean_path_dots_and_nul_rejection() {
    for clean in ["a", "a/b", "a/b/c.txt", "file.rs"] {
      assert!(is_clean_path(clean), "{clean}");
      assert!(
        matches!(resolve_path(clean), Ok(Cow::Borrowed(p)) if p == clean)
      );
    }
    for dirty in [".", "..", "a/.", "a/..", "a//b", "/a", "a/"] {
      assert!(!is_clean_path(dirty), "{dirty}");
    }
    assert_eq!(resolved(".").as_deref(), Some("."));
    assert_eq!(resolved("./.").as_deref(), Some("."));
    assert_eq!(resolved("./a/./b").as_deref(), Some("a/b"));

    assert!(matches!(path(String::from("a\0b")), Err(ErrorCode::Invalid)));
    assert!(matches!(path(String::from("./a\0b")), Err(ErrorCode::Invalid)));
  }

  #[test]
  fn file_time_update_rejects_out_of_range_nanos() {
    assert_eq!(
      file_time_update(NewTimestamp::NoChange).ok(),
      Some(FileTimeUpdate::Omit)
    );
    assert_eq!(
      file_time_update(NewTimestamp::Now).ok(),
      Some(FileTimeUpdate::Now)
    );
    assert_eq!(
      file_time_update(NewTimestamp::Timestamp(Instant {
        seconds: 123,
        nanoseconds: 456,
      }))
      .ok(),
      Some(FileTimeUpdate::At(FileTime { secs: 123, nanos: 456 }))
    );
    assert!(matches!(
      file_time_update(NewTimestamp::Timestamp(Instant {
        seconds: 0,
        nanoseconds: 1_000_000_000,
      })),
      Err(ErrorCode::Invalid)
    ));
  }

  #[test]
  fn stat_on_real_temp_file_and_dir() {
    use lio::{HandleOsExt, LioOsExt};
    use std::os::fd::OwnedFd;

    let dir = crate::test_util::TempDir::new("fs-stat");
    let file_path = dir.join("hello.txt");
    std::fs::write(&file_path, b"hello world").unwrap();

    let file = std::fs::File::open(&file_path).unwrap();
    let file_res = lio::Handle::from_owned_fd(OwnedFd::from(file));
    let dir_file = std::fs::File::open(dir.path()).unwrap();
    let dir_res = lio::Handle::from_owned_fd(OwnedFd::from(dir_file));

    let lio = lio::Lio::new(16).unwrap();
    let _guard = lio::install_global(lio.clone());
    let (file_raw, dir_raw) = crate::block_on(&lio, async move {
      let f = op(api::fstat(&file_res)).await.unwrap();
      let d = op(api::fstat(&dir_res)).await.unwrap();
      (f, d)
    })
    .unwrap();
    let file_stat = stat(file_raw);
    assert!(matches!(file_stat.type_, DescriptorType::RegularFile));
    assert_eq!(file_stat.size, 11);
    assert!(file_stat.link_count >= 1);
    assert!(file_stat.data_access_timestamp.is_some());
    assert!(file_stat.data_modification_timestamp.is_some());
    assert!(file_stat.status_change_timestamp.is_some());

    let dir_stat = stat(dir_raw);
    assert!(matches!(dir_stat.type_, DescriptorType::Directory));
  }

  #[test]
  fn preopen_dir_errors_and_ok() {
    use crate::bindings::wasi::filesystem::preopens::Host as PreopensHost;

    let dir = crate::test_util::TempDir::new("fs-preopen");
    let missing = dir.join("does-not-exist");
    assert_eq!(
      WasiCtx::builder().preopen_dir(&missing, "/").err().unwrap().kind(),
      std::io::ErrorKind::NotFound
    );

    let file = dir.join("plain.txt");
    std::fs::write(&file, b"x").unwrap();
    assert_eq!(
      WasiCtx::builder().preopen_dir(&file, "/").err().unwrap().kind(),
      std::io::ErrorKind::NotADirectory
    );

    let mut ctx =
      WasiCtx::builder().preopen_dir(dir.path(), "/guest").unwrap().build();
    let dirs = ctx.get_directories().unwrap();
    assert_eq!(dirs.len(), 1);
    assert_eq!(dirs[0].1, "/guest");
  }
}
