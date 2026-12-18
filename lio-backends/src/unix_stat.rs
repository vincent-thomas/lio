#![allow(clippy::useless_conversion)]
use crate::backend::sys::{FileStat, FileTime, FileType};

trait ToU64 {
  fn to_u64(self) -> u64;
}

impl ToU64 for i32 {
  fn to_u64(self) -> u64 {
    u64::from(self.cast_unsigned())
  }
}

impl ToU64 for u32 {
  fn to_u64(self) -> u64 {
    u64::from(self)
  }
}

impl ToU64 for i64 {
  fn to_u64(self) -> u64 {
    self.cast_unsigned()
  }
}

impl ToU64 for u64 {
  fn to_u64(self) -> u64 {
    self
  }
}

fn to_i64(v: impl Into<i64>) -> i64 {
  v.into()
}

fn file_time(
  secs: impl Into<i64>,
  nanos: impl TryInto<u32>,
) -> Option<FileTime> {
  let nanos = nanos.try_into().ok()?;
  FileTime::new(to_i64(secs), nanos)
}

#[allow(
  clippy::unnecessary_cast,
  reason = "mode_t is u16 on some BSDs and u32 on Linux"
)]
pub fn file_type_from_mode(mode: u32) -> FileType {
  match mode & u32::from(libc::S_IFMT) {
    bits if bits == u32::from(libc::S_IFREG) => FileType::File,
    bits if bits == u32::from(libc::S_IFDIR) => FileType::Directory,
    bits if bits == u32::from(libc::S_IFLNK) => FileType::Symlink,
    bits if bits == u32::from(libc::S_IFBLK) => FileType::BlockDevice,
    bits if bits == u32::from(libc::S_IFCHR) => FileType::CharDevice,
    bits if bits == u32::from(libc::S_IFIFO) => FileType::Fifo,
    bits if bits == u32::from(libc::S_IFSOCK) => FileType::Socket,
    _ => FileType::Unknown,
  }
}

#[allow(clippy::useless_conversion, clippy::unnecessary_fallible_conversions)]
pub fn file_stat_from_raw(stat: &libc::stat) -> FileStat {
  let mut out = FileStat::zeroed();
  out.file_type = file_type_from_mode(stat.st_mode.into());
  out.size = stat.st_size as u64;
  out.mode = stat.st_mode.into();
  out.nlink = u32::try_from(stat.st_nlink).unwrap_or(u32::MAX);
  out.uid = stat.st_uid;
  out.gid = stat.st_gid;
  out
    .with_dev(Some(stat.st_dev.to_u64()))
    .with_ino(Some(stat.st_ino.to_u64()))
    .with_accessed(file_time(stat.st_atime, stat.st_atime_nsec))
    .with_modified(file_time(stat.st_mtime, stat.st_mtime_nsec))
    .with_changed(file_time(stat.st_ctime, stat.st_ctime_nsec))
}

pub fn file_type_from_dirent_dtype(dtype: u8) -> Option<FileType> {
  match dtype {
    libc::DT_BLK => Some(FileType::BlockDevice),
    libc::DT_CHR => Some(FileType::CharDevice),
    libc::DT_DIR => Some(FileType::Directory),
    libc::DT_FIFO => Some(FileType::Fifo),
    libc::DT_LNK => Some(FileType::Symlink),
    libc::DT_REG => Some(FileType::File),
    libc::DT_SOCK => Some(FileType::Socket),
    _ => None,
  }
}
