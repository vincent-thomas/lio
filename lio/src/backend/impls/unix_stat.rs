//! Conversions from Unix `stat`/`dirent` data into lio's portable metadata types.

use crate::backend::op::{FileStat, FileTime, FileType};

/// Widens a platform integer (`dev_t`, `ino_t`) to `u64` without casts that
/// clippy flags as unnecessary on platforms where the type is already `u64`.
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

/// Widens a platform signed integer (`time_t`) to `i64`.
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

/// File type encoded in the Unix mode bits (`S_IFMT`).
///
/// Permission bits are ignored. A mode this table does not name is
/// [`FileType::Unknown`].
#[allow(
  clippy::unnecessary_cast,
  reason = "mode_t is u16 on some BSDs and u32 on Linux"
)]
pub(crate) fn file_type_from_mode(mode: u32) -> FileType {
  match mode & libc::S_IFMT as u32 {
    bits if bits == libc::S_IFREG as u32 => FileType::File,
    bits if bits == libc::S_IFDIR as u32 => FileType::Directory,
    bits if bits == libc::S_IFLNK as u32 => FileType::Symlink,
    bits if bits == libc::S_IFBLK as u32 => FileType::BlockDevice,
    bits if bits == libc::S_IFCHR as u32 => FileType::CharDevice,
    bits if bits == libc::S_IFIFO as u32 => FileType::Fifo,
    bits if bits == libc::S_IFSOCK as u32 => FileType::Socket,
    _ => FileType::Unknown,
  }
}

#[allow(clippy::useless_conversion)]
pub(crate) fn file_stat_from_raw(stat: &libc::stat) -> FileStat {
  let file_type = file_type_from_mode(stat.st_mode.into());

  FileStat {
    file_type,
    size: stat.st_size as u64,
    permissions: (stat.st_mode & 0o7777).into(),
    mode: stat.st_mode.into(),
    nlink: stat.st_nlink.into(),
    uid: stat.st_uid,
    gid: stat.st_gid,
    dev: Some(stat.st_dev.to_u64()),
    ino: Some(stat.st_ino.to_u64()),
    accessed: file_time(stat.st_atime, stat.st_atime_nsec),
    modified: file_time(stat.st_mtime, stat.st_mtime_nsec),
    changed: file_time(stat.st_ctime, stat.st_ctime_nsec),
  }
}

pub(crate) fn file_type_from_dirent_dtype(dtype: u8) -> Option<FileType> {
  match dtype {
    libc::DT_BLK => Some(FileType::BlockDevice),
    libc::DT_CHR => Some(FileType::CharDevice),
    libc::DT_DIR => Some(FileType::Directory),
    libc::DT_FIFO => Some(FileType::Fifo),
    libc::DT_LNK => Some(FileType::Symlink),
    libc::DT_REG => Some(FileType::File),
    libc::DT_SOCK => Some(FileType::Socket),
    libc::DT_UNKNOWN => None,
    _ => None,
  }
}

#[cfg(test)]
#[allow(
  clippy::unnecessary_cast,
  reason = "mode_t is u16 on some BSDs and u32 on Linux"
)]
mod tests {
  use super::*;

  #[test]
  fn mode_bits_name_every_file_type_and_ignore_permissions() {
    let cases = [
      (libc::S_IFREG, FileType::File),
      (libc::S_IFDIR, FileType::Directory),
      (libc::S_IFLNK, FileType::Symlink),
      (libc::S_IFBLK, FileType::BlockDevice),
      (libc::S_IFCHR, FileType::CharDevice),
      (libc::S_IFIFO, FileType::Fifo),
      (libc::S_IFSOCK, FileType::Socket),
    ];
    for (bits, kind) in cases {
      assert_eq!(file_type_from_mode(bits as u32), kind);
      assert_eq!(file_type_from_mode((bits as u32) | 0o640), kind);
    }
    assert_eq!(file_type_from_mode(0o640), FileType::Unknown);
    assert_eq!(file_type_from_mode(0), FileType::Unknown);
  }

  #[test]
  fn stat_copies_size_owner_link_count_and_permissions() {
    // SAFETY: `stat` is plain data. Every field the conversion reads is set below.
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    stat.st_mode = ((libc::S_IFREG as u32) | 0o640) as _;
    stat.st_size = 12 as _;
    stat.st_nlink = 2 as _;
    stat.st_uid = 7 as _;
    stat.st_gid = 8 as _;
    stat.st_dev = 99 as _;
    stat.st_ino = 12345 as _;
    stat.st_atime = 1_700_000_001 as _;
    stat.st_atime_nsec = 111_000 as _;
    stat.st_mtime = 1_700_000_002 as _;
    stat.st_mtime_nsec = 222_000 as _;
    stat.st_ctime = 1_700_000_003 as _;
    stat.st_ctime_nsec = 333_000 as _;

    let got = file_stat_from_raw(&stat);
    assert_eq!(got.file_type, FileType::File);
    assert_eq!(got.size, 12);
    assert_eq!(got.permissions, 0o640);
    assert_eq!(got.nlink, 2);
    assert_eq!(got.uid, 7);
    assert_eq!(got.gid, 8);
    assert_eq!(got.mode & 0o7777, 0o640);
    assert_eq!(got.dev, Some(99));
    assert_eq!(got.ino, Some(12345));
    assert_eq!(
      got.accessed,
      Some(FileTime { secs: 1_700_000_001, nanos: 111_000 })
    );
    assert_eq!(
      got.modified,
      Some(FileTime { secs: 1_700_000_002, nanos: 222_000 })
    );
    assert_eq!(
      got.changed,
      Some(FileTime { secs: 1_700_000_003, nanos: 333_000 })
    );
  }
}
