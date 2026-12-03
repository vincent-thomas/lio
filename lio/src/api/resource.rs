//! Resource management for file descriptors and handles.
//!
//! This module provides the [`Resource`] type, which is lio's abstraction around
//! platform-specific I/O resources (file descriptors on Unix and some other platforms, handles on Windows).
//!
//! ```rust,no_run
//! use std::ffi::CString;
//! use lio::api::resource::Resource;
//!
//! async fn example() -> std::io::Result<()> {
//!     # let dir = Resource::cwd();
//!     let path = CString::new("/tmp/test").unwrap();
//!     let fd: Resource = lio::api::openat(
//!         &dir,
//!         path,
//!         lio::api::OpenFlags::READ,
//!         lio::api::FileMode::empty(),
//!     )
//!     .await?;
//!
//!     // Use the resource...
//!     // Resource is automatically closed when dropped.
//!     Ok(())
//! }
//! ```
//!
//! # Cloning and Sharing
//!
//! Cloning [`Resource`]'s is very cheap, all clones point to the same
//! underlying file descriptor/handle:
//!
//! ```rust
//! use lio::api::resource::Resource;
//!
//! async fn share_resource(fd: Resource) {
//!     let fd_clone = fd.clone(); // Points to the same file descriptor
//!
//!     // Both fd and fd_clone refer to the same resource.
//!     // The resource is closed when all clones are dropped.
//! }
//! ```
//!
//! # Creating Resources
//!
//! Resources are typically obtained from lio I/O operations:
//!
//! ```rust,no_run
//! use std::ffi::CString;
//! use lio::api::resource::Resource;
//!
//! async fn open_file() -> std::io::Result<Resource> {
//!     # let dir = Resource::cwd();
//!     let path = CString::new("/tmp/test").unwrap();
//!     let resource: Resource =
//!         lio::api::openat(&dir, path, lio::api::OpenFlags::READ, lio::api::FileMode::empty()).await?;
//!     Ok(resource)
//! }
//!
//! async fn create_socket() -> std::io::Result<Resource> {
//!     let sock: Resource = lio::api::socket(
//!         lio::api::SockDomain::IPV4,
//!         lio::api::SockType::STREAM,
//!         lio::api::SockProto::DEFAULT,
//!     ).await?;
//!     Ok(sock)
//! }
//! ```
//!
//! Or by adopting a descriptor the standard library already owns:
//!
//! ```rust
//! use std::fs::File;
//! use lio::api::resource::Resource;
//!
//! #[cfg(any(unix, target_os = "wasi"))]
//! fn from_file(file: File) -> Resource {
//!     use std::os::fd::OwnedFd;
//!     Resource::from(OwnedFd::from(file))
//! }
//!
//! #[cfg(windows)]
//! fn from_file(file: File) -> Resource {
//!     use std::os::windows::io::OwnedHandle;
//!     Resource::from(OwnedHandle::from(file))
//! }
//! ```

use std::cell::Cell;
use std::io;
use std::sync::Arc;

use crate::Lio;
use crate::alloc::AllocRc;
use crate::backend::op::{FixedSlot, OpFd};
use crate::driver::WeakLio;

/// The native value behind a [`Resource`]: a file descriptor on Unix, a
/// handle (or socket) on Windows.
#[cfg(any(unix, target_os = "wasi"))]
pub type RawResource = std::os::fd::RawFd;

/// The native value behind a [`Resource`]: a file descriptor on Unix, a
/// handle (or socket) on Windows.
#[cfg(windows)]
pub type RawResource = std::os::windows::io::RawHandle;

#[cfg(windows)]
use std::os::windows::io::RawHandle;

/// Converts a successful completion result into the descriptor it carries,
/// rejecting values that are negative or out of range.
#[cfg(any(unix, target_os = "wasi"))]
fn raw_from_result(result: isize) -> Option<RawResource> {
  RawResource::try_from(result).ok().filter(|fd| *fd >= 0)
}

/// Converts a successful completion result into the handle it carries,
/// rejecting the null and pseudo-handle range.
#[cfg(windows)]
fn raw_from_result(result: isize) -> Option<RawResource> {
  (result > 0).then_some(result as RawResource)
}

/// How an owned [`Resource`] is closed.
///
/// Backends return one from
/// [`IoBackend::resource_close`](crate::backend::IoBackend::resource_close).
/// lio invokes it when the last clone of a resource that backend produced is
/// dropped. The function itself is not callable from outside this crate:
/// closing an arbitrary raw descriptor is not a safe operation.
#[derive(Clone, Copy)]
pub struct ResourceClose {
  close: fn(RawResource),
}

/// Closes one native descriptor/handle.
///
/// # Safety
///
/// Only as [`ResourceClose::native`]: the argument is an owned descriptor
/// closed exactly once.
fn noop_close(_raw: RawResource) {}

fn close_owned(raw: RawResource) {
  // SAFETY: the caller is `ResourceClose::call`, which runs for an owned
  // resource exactly once.
  unsafe { crate::backend::native::close(raw) }
}

impl ResourceClose {
  /// Closes nothing.
  ///
  /// For a backend whose descriptors are not OS resources.
  pub const fn noop() -> Self {
    Self { close: noop_close }
  }

  /// Closes native OS descriptors/handles.
  pub const fn native() -> Self {
    Self { close: close_owned }
  }

  /// Closes resources with `close`, for a backend whose resources are not
  /// native descriptors.
  #[cfg_attr(not(target_os = "wasi"), allow(dead_code))]
  pub(crate) const fn with(close: fn(RawResource)) -> Self {
    Self { close }
  }

  pub(crate) fn call(self, raw: RawResource) {
    (self.close)(raw)
  }
}

impl PartialEq for ResourceClose {
  fn eq(&self, other: &Self) -> bool {
    std::ptr::fn_addr_eq(self.close, other.close)
  }
}

impl Eq for ResourceClose {}

impl std::fmt::Debug for ResourceClose {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.write_str("ResourceClose")
  }
}

// SAFETY: a raw handle is an opaque identifier; like `OwnedHandle`, owning
// or sharing it across threads is sound.
#[cfg(windows)]
unsafe impl Send for InnerResource {}
// SAFETY: see `Send` above; `InnerResource` has no interior mutability.
#[cfg(windows)]
unsafe impl Sync for InnerResource {}

/// Internal resource with automatic cleanup support.
struct InnerResource {
  /// The platform-specific resource (RawFd on Unix, RawHandle on Windows)
  inner: RawResource,
  /// How to close `inner` on drop; `None` for borrowed resources.
  close: Option<ResourceClose>,
}

impl InnerResource {
  /// Creates a new owned resource that `close` releases on drop.
  fn new(inner: RawResource, close: ResourceClose) -> Self {
    Self { inner, close: Some(close) }
  }

  /// Creates a new borrowed resource that will NOT be closed on drop.
  fn new_borrowed(inner: RawResource) -> Self {
    Self { inner, close: None }
  }
}

impl Drop for InnerResource {
  /// Closes the resource with its owner's close function, if it is owned.
  fn drop(&mut self) {
    if let Some(close) = self.close {
      // `close` is the closer paired with this owned descriptor at creation.
      close.call(self.inner);
    }
  }
}

/// A reference-counted, platform-independent wrapper around OS I/O resources.
///
/// See the [module documentation](self) for usage examples and details.
#[derive(Clone)]
pub struct Resource(Arc<InnerResource>);

impl Resource {
  /// A handle to the same resource that is not counted.
  ///
  /// # Safety
  ///
  /// The result is never dropped, and is not used once this handle, or
  /// what it was moved to, is gone.
  #[inline]
  pub(crate) unsafe fn alias(&self) -> Resource {
    // SAFETY: a bitwise copy of the handle. The caller never drops it, so
    // the count it did not take is never given back.
    unsafe { std::ptr::read(self) }
  }

  /// Names this resource without keeping it open.
  #[cfg_attr(
    any(not(unix), not(feature = "backend_impls")),
    allow(dead_code, reason = "used by the readiness poller")
  )]
  pub(crate) fn downgrade(&self) -> WeakResource {
    WeakResource(Arc::downgrade(&self.0))
  }
}

/// One resource, named without keeping it open.
///
/// A descriptor's number is reused once it is closed, so the number alone
/// does not say which resource it is. This does: [`is`](Self::is) answers
/// whether a live resource is the one this was made from. While this lives,
/// the resource's allocation does too, so no other resource can take its
/// address.
#[cfg_attr(
  any(not(unix), not(feature = "backend_impls")),
  allow(dead_code, reason = "used by the readiness poller")
)]
pub(crate) struct WeakResource(std::sync::Weak<InnerResource>);

#[cfg_attr(
  any(not(unix), not(feature = "backend_impls")),
  allow(dead_code, reason = "used by the readiness poller")
)]
impl WeakResource {
  /// Whether `resource` is the one this was made from.
  ///
  /// When it is, that resource has not been closed: `resource` holds it
  /// open. When it is not, this one may have been closed, and its
  /// descriptor's number given to another.
  pub(crate) fn is(&self, resource: &Resource) -> bool {
    std::ptr::eq(self.0.as_ptr(), Arc::as_ptr(&resource.0))
  }
}

/// Trait for types that can be converted into a [`Resource`].
///
/// This trait is implemented by high-level types like `Socket`, `TcpSocket`, and
/// `TcpListener` (in the `net` module, requires `high` feature) to allow conversion
/// to the underlying resource.
///
/// # Examples
///
/// ```rust,ignore
/// use lio::api::resource::{Resource, IntoResource};
/// use lio::net::Socket;
///
/// fn take_resource(res: impl IntoResource) {
///     let resource: Resource = res.into_resource();
///     // Use the resource...
/// }
///
/// let socket = Socket::new(lio::api::SockDomain::IPV4, lio::api::SockType::STREAM, lio::api::SockProto::DEFAULT).await?;
/// take_resource(socket);
/// ```
pub trait IntoResource {
  /// Consumes `self` and returns the underlying [`Resource`].
  ///
  /// This transfers ownership of the resource to the caller.
  fn into_resource(self) -> Resource;
}

/// Trait for types that can provide a reference to their underlying [`Resource`].
///
/// This trait is implemented by high-level types that wrap a [`Resource`] and need
/// to provide temporary access to it without transferring ownership.
///
/// # Examples
///
/// ```rust,ignore
/// use lio::api::resource::{Resource, AsResource};
/// use lio::net::Socket;
///
/// fn inspect_resource(obj: &impl AsResource) {
///     let resource: &Resource = obj.as_resource();
///     println!("Resource count: {}", resource.count());
/// }
///
/// let socket = Socket::new(lio::api::SockDomain::IPV4, lio::api::SockType::STREAM, lio::api::SockProto::DEFAULT).await?;
/// inspect_resource(&socket);
/// // socket is still usable here
/// ```
pub trait AsResource {
  /// Returns a reference to the underlying [`Resource`].
  ///
  /// This borrows the resource without transferring ownership.
  fn as_resource(&self) -> &Resource;
}

/// Direct implementation for [`Resource`] itself.
///
/// This allows using a `Resource` directly where `AsResource` is expected.
impl AsResource for &Resource {
  fn as_resource(&self) -> &Resource {
    self
  }
}

impl AsResource for Resource {
  fn as_resource(&self) -> &Resource {
    self
  }
}

/// Trait for types that can be constructed from a [`Resource`].
///
/// This trait is implemented by high-level types like `Socket`, `TcpSocket`, and
/// `TcpListener` (in the `net` module, requires `high` feature) to allow wrapping
/// a raw [`Resource`] in a typed interface.
///
/// # Safety Contract
///
/// Implementors guarantee that the [`Resource`] is compatible with the type being
/// constructed. For example, constructing a `TcpSocket` from a resource requires
/// that the resource is actually a TCP socket file descriptor.
pub trait FromResource {
  /// Creates `Self` from a [`Resource`].
  ///
  /// # Safety Contract
  ///
  /// The caller must ensure that the `resource` is compatible with the type
  /// being created. For example, creating a TCP socket wrapper requires that
  /// the resource is actually a TCP socket.
  ///
  /// Violating this contract may lead to incorrect behavior when operations
  /// are performed on the wrapped resource.
  fn from_resource(resource: Resource) -> Self;
}

#[cfg(any(unix, target_os = "wasi"))]
impl std::os::fd::AsFd for Resource {
  fn as_fd(&self) -> std::os::fd::BorrowedFd<'_> {
    assert!(
      crate::backend::native::is_os_descriptor(self.0.inner),
      "resource is not an open descriptor"
    );
    // SAFETY: public constructors only produce a non-negative descriptor
    // when it is owned and open (or a duplicate of one). Sentinels fail
    // the assert above.
    unsafe { std::os::fd::BorrowedFd::borrow_raw(self.0.inner) }
  }
}

#[cfg(any(unix, target_os = "wasi"))]
impl std::os::fd::AsRawFd for Resource {
  fn as_raw_fd(&self) -> std::os::fd::RawFd {
    self.0.inner
  }
}

#[cfg(windows)]
impl std::os::windows::io::AsHandle for Resource {
  fn as_handle(&self) -> std::os::windows::io::BorrowedHandle<'_> {
    assert!(
      crate::backend::native::is_os_descriptor(self.0.inner),
      "resource is not an open handle"
    );
    // SAFETY: as the Unix `AsFd` impl. The assert rejects null and the
    // cwd sentinel, which `BorrowedHandle` cannot represent.
    unsafe { std::os::windows::io::BorrowedHandle::borrow_raw(self.0.inner) }
  }
}

#[cfg(windows)]
impl std::os::windows::io::AsRawHandle for Resource {
  fn as_raw_handle(&self) -> RawHandle {
    self.0.inner
  }
}

#[cfg(any(unix, target_os = "wasi"))]
impl From<std::os::fd::OwnedFd> for Resource {
  fn from(fd: std::os::fd::OwnedFd) -> Self {
    use std::os::fd::IntoRawFd;
    Self::from_owned(fd.into_raw_fd())
  }
}

#[cfg(windows)]
impl From<std::os::windows::io::OwnedHandle> for Resource {
  fn from(handle: std::os::windows::io::OwnedHandle) -> Self {
    use std::os::windows::io::IntoRawHandle;
    Self::from_owned(handle.into_raw_handle())
  }
}

#[cfg(windows)]
impl From<std::os::windows::io::OwnedSocket> for Resource {
  fn from(socket: std::os::windows::io::OwnedSocket) -> Self {
    use std::os::windows::io::IntoRawSocket;
    Self::from_owned(socket.into_raw_socket() as RawHandle)
  }
}

impl Resource {
  fn from_owned(raw: RawResource) -> Self {
    Resource(Arc::new(InnerResource::new(raw, ResourceClose::native())))
  }

  /// Borrows a process-owned descriptor. Dropping it does not close `raw`.
  fn borrow_stdio(raw: RawResource) -> Self {
    Resource(Arc::new(InnerResource::new_borrowed(raw)))
  }
  /// Takes ownership of the descriptor/handle a resource-creating
  /// operation completed with.
  ///
  /// The resource is closed with the close function of the backend that
  /// produced the completion.
  ///
  /// # Safety
  ///
  /// A non-negative `completion.result()` must carry a newly created
  /// descriptor/handle owned by the caller.
  ///
  /// # Errors
  ///
  /// A negative result is the operation's error code. A non-negative result
  /// that does not fit a [`RawResource`] is reported as
  /// [`io::ErrorKind::InvalidData`] instead of being truncated.
  pub(crate) unsafe fn from_completion(
    completion: &crate::api::op::Completion,
  ) -> io::Result<Self> {
    if completion.result() < 0 {
      return Err(completion.os_error());
    }
    let raw = raw_from_result(completion.result()).ok_or_else(|| {
      io::Error::new(
        io::ErrorKind::InvalidData,
        "backend completed with an invalid resource",
      )
    })?;
    Ok(Resource(Arc::new(InnerResource::new(raw, completion.resource_close()))))
  }

  /// Borrows `raw` without closing it on drop.
  ///
  /// # Safety
  ///
  /// `raw` is either a sentinel this crate understands ([`cwd`](Self::cwd),
  /// [`invalid`](Self::invalid)) or stays open for every use of the returned
  /// resource and its clones. It must not be an owned descriptor: nothing
  /// closes it.
  pub(crate) unsafe fn borrow_raw(raw: RawResource) -> Self {
    Resource(Arc::new(InnerResource::new_borrowed(raw)))
  }

  /// A resource that is not an open descriptor.
  ///
  /// Dropping it closes nothing. Submitting I/O on it fails with a bad-handle
  /// error. [`std::os::fd::AsFd`] (and the Windows handle equivalent) panics:
  /// there is no open descriptor to borrow.
  pub fn invalid() -> Self {
    // SAFETY: `INVALID` is never open and is never closed.
    unsafe { Self::borrow_raw(crate::backend::native::INVALID) }
  }

  /// Duplicates an open descriptor so the copy is owned by the result.
  ///
  /// # Errors
  ///
  /// The descriptor cannot be duplicated, including sentinels from
  /// [`cwd`](Self::cwd) and [`invalid`](Self::invalid).
  #[cfg(any(unix, target_os = "wasi"))]
  pub fn try_duplicate(&self) -> io::Result<Self> {
    crate::backend::native::duplicate(self.0.inner).map(Self::from_owned)
  }

  /// Duplicates an open handle so the copy is owned by the result.
  ///
  /// # Errors
  ///
  /// The handle cannot be duplicated, including sentinels from
  /// [`cwd`](Self::cwd) and [`invalid`](Self::invalid).
  #[cfg(windows)]
  pub fn try_duplicate(&self) -> io::Result<Self> {
    crate::backend::native::duplicate(self.0.inner).map(Self::from_owned)
  }

  /// Duplicates a borrowed descriptor. The original stays open; the result
  /// owns the copy and closes it on drop.
  ///
  /// # Errors
  ///
  /// As [`try_duplicate`](Self::try_duplicate).
  #[cfg(any(unix, target_os = "wasi"))]
  pub fn duplicate_of(fd: impl std::os::fd::AsFd) -> io::Result<Self> {
    use std::os::fd::AsRawFd;
    crate::backend::native::duplicate(fd.as_fd().as_raw_fd())
      .map(Self::from_owned)
  }

  /// Duplicates a borrowed handle. The original stays open; the result owns
  /// the copy and closes it on drop.
  ///
  /// # Errors
  ///
  /// As [`try_duplicate`](Self::try_duplicate).
  #[cfg(windows)]
  pub fn duplicate_of(
    handle: impl std::os::windows::io::AsHandle,
  ) -> io::Result<Self> {
    use std::os::windows::io::AsRawHandle;
    crate::backend::native::duplicate(handle.as_handle().as_raw_handle())
      .map(Self::from_owned)
  }
}

impl Resource {
  /// Borrows the process standard output.
  ///
  /// Dropping the returned resource does not close the process stdout.
  /// [`try_duplicate`](Self::try_duplicate) returns an owned descriptor that
  /// is closed on drop.
  ///
  /// # Examples
  ///
  /// ```rust,no_run
  /// use lio::api::resource::Resource;
  ///
  /// let stdout = Resource::stdout();
  /// // Use stdout for async I/O...
  /// ```
  pub fn stdout() -> Self {
    Self::borrow_stdio(crate::backend::native::stdout())
  }

  /// Borrows the process standard error.
  ///
  /// Dropping the returned resource does not close the process stderr.
  /// [`try_duplicate`](Self::try_duplicate) returns an owned descriptor that
  /// is closed on drop.
  ///
  /// # Examples
  ///
  /// ```rust,no_run
  /// use lio::api::resource::Resource;
  ///
  /// let stderr = Resource::stderr();
  /// // Use stderr for async I/O...
  /// ```
  pub fn stderr() -> Self {
    Self::borrow_stdio(crate::backend::native::stderr())
  }

  /// Borrows the process standard input.
  ///
  /// Dropping the returned resource does not close the process stdin.
  /// [`try_duplicate`](Self::try_duplicate) returns an owned descriptor that
  /// is closed on drop.
  ///
  /// # Examples
  ///
  /// ```rust,no_run
  /// use lio::api::resource::Resource;
  ///
  /// let stdin = Resource::stdin();
  /// // Use stdin for async I/O...
  /// ```
  pub fn stdin() -> Self {
    Self::borrow_stdio(crate::backend::native::stdin())
  }

  /// Returns a `Resource` representing the current working directory.
  ///
  /// This is a special resource that can be used with `openat` and similar
  /// operations to resolve paths relative to the current working directory.
  ///
  /// Unlike other resources, this does **not** represent a real file descriptor
  /// and will not be closed when dropped. It uses the special `AT_FDCWD` constant.
  ///
  /// # Examples
  ///
  /// ```rust,no_run
  /// use lio::api::resource::Resource;
  /// use std::ffi::CString;
  ///
  /// async fn open_file() -> std::io::Result<Resource> {
  ///     let cwd = Resource::cwd();
  ///     let path = CString::new("myfile.txt").unwrap();
  ///     lio::api::openat(
  ///         &cwd,
  ///         path,
  ///         lio::api::OpenFlags::READ,
  ///         lio::api::FileMode::empty(),
  ///     )
  ///     .await
  /// }
  /// ```
  pub fn cwd() -> Self {
    // SAFETY: the cwd value is a sentinel the backends resolve (`AT_FDCWD` on
    // Unix); it is borrowed and therefore never closed. `AsFd`/`AsHandle`
    // panic on it instead of borrowing a non-descriptor.
    unsafe { Self::borrow_raw(crate::backend::native::CWD) }
  }

  /// Returns the number of strong references to this resource.
  ///
  /// This counts how many `Resource` instances point to the same underlying
  /// file descriptor or handle. When the count reaches zero, the resource
  /// will be automatically closed.
  ///
  /// # Returns
  ///
  /// The number of `Resource` instances sharing this resource.
  ///
  /// # Examples
  ///
  /// ```
  /// use lio::api::resource::Resource;
  ///
  /// // Create a resource (using stdout as an example)
  /// let resource = Resource::stdout();
  /// assert_eq!(resource.count(), 1);
  ///
  /// let clone = resource.clone();
  /// assert_eq!(resource.count(), 2);
  /// assert_eq!(clone.count(), 2);
  ///
  /// drop(clone);
  /// assert_eq!(resource.count(), 1);
  /// ```
  pub fn count(&self) -> usize {
    Arc::strong_count(&self.0)
  }

  /// Whether dropping this value closes the underlying descriptor.
  ///
  /// That is true only for the last clone of an owned resource. A borrowed
  /// resource never closes: stdout, stdin, stderr, [`cwd`](Self::cwd), and
  /// [`invalid`](Self::invalid).
  ///
  /// # Examples
  ///
  /// ```
  /// use lio::api::resource::Resource;
  ///
  /// let stdout = Resource::stdout();
  /// assert!(!stdout.will_close());
  ///
  /// let clone = stdout.clone();
  /// assert!(!stdout.will_close());
  /// assert!(!clone.will_close());
  /// ```
  pub fn will_close(&self) -> bool {
    self.0.close.is_some() && self.count() == 1
  }
}

impl std::fmt::Debug for Resource {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.write_str("Resource")
  }
}

struct FixedInner {
  slot: FixedSlot,
  opened: Cell<bool>,
  handled: Cell<bool>,
  open_err: Cell<Option<i32>>,
  lio: WeakLio,
}

impl Drop for FixedInner {
  fn drop(&mut self) {
    if self.handled.get() {
      return;
    }
    if let Some(lio) = self.lio.upgrade() {
      if self.opened.get() {
        lio.close_fixed_slot(self.slot);
      } else {
        lio.release_fixed_slot(self.slot);
      }
    }
  }
}

#[derive(Clone)]
enum DirectRepr {
  Fixed(AllocRc<FixedInner>),
  Os(Resource),
}

/// A ring-local direct file descriptor.
///
/// On Linux `io_uring`, a `DirectResource` refers to a slot in the ring's
/// registered fixed-file table (`IOSQE_FIXED_FILE`). Creating, using, and
/// closing one bypasses the process-wide POSIX file descriptor table lock.
///
/// Because fixed-file slots belong to a single [`Lio`](crate::Lio) instance,
/// `DirectResource` is `!Send` and `!Sync`, and is cheaply cloneable via
/// single-threaded reference counting. Dropping the last clone submits an
/// asynchronous direct close on its ring (or relies on the kernel closing the
/// fixed-file table when the ring itself is dropped).
///
/// On platforms without fixed-file tables (macOS, Windows, WASI, or
/// [`ScriptedBackend`](crate::backend::testing::ScriptedBackend)), a
/// `DirectResource` transparently wraps a [`Resource`].
#[derive(Clone)]
pub struct DirectResource(DirectRepr);

impl DirectResource {
  pub(crate) fn from_fixed_slot(slot: FixedSlot, lio: WeakLio) -> Self {
    let alloc = lio.alloc_handle();
    Self(DirectRepr::Fixed(AllocRc::new_in(
      FixedInner {
        slot,
        opened: Cell::new(true),
        handled: Cell::new(false),
        open_err: Cell::new(None),
        lio,
      },
      alloc,
    )))
  }

  pub(crate) fn pending_chain_slot(slot: FixedSlot, lio: WeakLio) -> Self {
    let alloc = lio.alloc_handle();
    Self(DirectRepr::Fixed(AllocRc::new_in(
      FixedInner {
        slot,
        opened: Cell::new(false),
        handled: Cell::new(false),
        open_err: Cell::new(None),
        lio,
      },
      alloc,
    )))
  }

  pub(crate) fn from_os(resource: Resource) -> Self {
    Self(DirectRepr::Os(resource))
  }

  /// Returns the number of strong references to this direct resource.
  pub fn count(&self) -> usize {
    match &self.0 {
      DirectRepr::Fixed(inner) => AllocRc::strong_count(inner),
      DirectRepr::Os(res) => res.count(),
    }
  }

  /// Whether this resource is backed by a ring-local fixed file slot
  /// (as opposed to an OS [`Resource`] fallback).
  pub fn is_direct(&self) -> bool {
    matches!(self.0, DirectRepr::Fixed(_))
  }

  /// Whether dropping this handle will close the underlying descriptor.
  pub fn will_close(&self) -> bool {
    match &self.0 {
      DirectRepr::Fixed(inner) => {
        AllocRc::strong_count(inner) == 1
          && inner.opened.get()
          && !inner.handled.get()
      }
      DirectRepr::Os(res) => res.will_close(),
    }
  }

  /// Returns the underlying OS [`Resource`] if this handle is using the
  /// non-direct fallback, or `None` if it is a ring-local fixed file slot.
  pub fn as_os_resource(&self) -> Option<&Resource> {
    match &self.0 {
      DirectRepr::Os(res) => Some(res),
      DirectRepr::Fixed(_) => None,
    }
  }

  pub(crate) fn fixed_slot(&self) -> Option<FixedSlot> {
    match &self.0 {
      DirectRepr::Fixed(inner) => Some(inner.slot),
      DirectRepr::Os(_) => None,
    }
  }

  pub(crate) fn fixed_slot_for(
    &self,
    lio: &Lio,
  ) -> io::Result<Option<FixedSlot>> {
    match &self.0 {
      DirectRepr::Os(_) => Ok(None),
      DirectRepr::Fixed(inner) => {
        if !inner.lio.is(lio) {
          return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "direct resource belongs to a different Lio instance",
          ));
        }
        if inner.handled.get() {
          return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "direct resource is already closed",
          ));
        }
        Ok(Some(inner.slot))
      }
    }
  }

  pub(crate) fn record_chain_open(&self, done: &crate::api::op::Completion) {
    let DirectRepr::Fixed(inner) = &self.0 else {
      unreachable!("chain open recorded on non-fixed DirectResource");
    };
    if done.result() >= 0 {
      inner.opened.set(true);
    } else {
      inner.open_err.set(done.os_error().raw_os_error());
    }
  }

  pub(crate) fn finish_chain_close(&self, done: &crate::api::op::Completion) {
    let DirectRepr::Fixed(inner) = &self.0 else {
      unreachable!("chain close recorded on non-fixed DirectResource");
    };
    if done.result() >= 0 || !inner.opened.get() {
      inner.handled.set(true);
      if let Some(lio) = inner.lio.upgrade() {
        lio.release_fixed_slot(inner.slot);
      }
    }
  }

  pub(crate) fn into_kept(self) -> io::Result<Self> {
    let DirectRepr::Fixed(inner) = &self.0 else {
      unreachable!("chain keep called on non-fixed DirectResource");
    };
    if inner.opened.get() {
      Ok(self)
    } else {
      let err = match inner.open_err.get() {
        Some(code) => io::Error::from_raw_os_error(code),
        None => {
          io::Error::new(io::ErrorKind::Interrupted, "operation cancelled")
        }
      };
      Err(err)
    }
  }

  pub(crate) fn take_fixed_for_close(self) -> Option<(FixedSlot, WeakLio)> {
    match &self.0 {
      DirectRepr::Fixed(inner)
        if AllocRc::strong_count(inner) == 1
          && inner.opened.get()
          && !inner.handled.get() =>
      {
        inner.handled.set(true);
        Some((inner.slot, inner.lio.clone()))
      }
      _ => None,
    }
  }

  pub(crate) fn take_fixed_for_close_on(
    self,
    lio: &Lio,
  ) -> io::Result<Option<(FixedSlot, WeakLio)>> {
    if let DirectRepr::Fixed(inner) = &self.0
      && !inner.lio.is(lio)
    {
      return Err(io::Error::new(
        io::ErrorKind::InvalidInput,
        "direct resource belongs to a different Lio instance",
      ));
    }
    Ok(self.take_fixed_for_close())
  }
}

impl std::fmt::Debug for DirectResource {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    match &self.0 {
      DirectRepr::Fixed(inner) => {
        f.debug_tuple("DirectResource::Fixed").field(&inner.slot).finish()
      }
      DirectRepr::Os(_) => f.write_str("DirectResource::Os"),
    }
  }
}

/// An I/O descriptor that is either an OS [`Resource`] or a ring-local
/// [`DirectResource`].
#[derive(Clone, Debug)]
pub enum Descriptor {
  /// A regular OS file descriptor or handle.
  Os(Resource),
  /// A ring-local direct descriptor (or its OS fallback).
  Direct(DirectResource),
}

impl Descriptor {
  #[inline]
  pub(crate) fn validate_for(&self, lio: &Lio) -> io::Result<()> {
    if let Descriptor::Direct(direct) = self {
      direct.fixed_slot_for(lio)?;
    }
    Ok(())
  }

  /// # Safety
  ///
  /// The returned `OpFd::Os` alias must not be dropped (must be wrapped in
  /// `BorrowedOp::aliasing`), `self` must stay alive until completion, and
  /// `validate_for` must have succeeded on the target `Lio`.
  #[inline]
  pub(crate) unsafe fn alias_op_fd(&self) -> OpFd {
    match self {
      Descriptor::Os(res) => {
        // SAFETY: caller keeps `self` alive and never drops the alias.
        OpFd::Os(unsafe { res.alias() })
      }
      Descriptor::Direct(direct) => match &direct.0 {
        DirectRepr::Os(res) => {
          // SAFETY: caller keeps `self` alive and never drops the alias.
          OpFd::Os(unsafe { res.alias() })
        }
        DirectRepr::Fixed(inner) => {
          assert!(!inner.handled.get());
          OpFd::Direct(inner.slot)
        }
      },
    }
  }

  #[inline]
  pub(crate) fn owned_op_fd(&self, lio: &Lio) -> io::Result<OpFd> {
    match self {
      Descriptor::Os(res) => Ok(OpFd::Os(res.clone())),
      Descriptor::Direct(direct) => match &direct.0 {
        DirectRepr::Os(res) => Ok(OpFd::Os(res.clone())),
        DirectRepr::Fixed(_) => {
          let Some(slot) = direct.fixed_slot_for(lio)? else {
            unreachable!("fixed DirectResource always yields a slot");
          };
          Ok(OpFd::Direct(slot))
        }
      },
    }
  }
}

/// Trait for types that can be passed as a descriptor to [`api`](crate::api)
/// operations.
///
/// Implemented automatically for every [`AsResource`] type (including
/// [`Resource`], `File`, `TcpSocket`, `TcpListener`, etc.) as well as
/// [`DirectResource`].
pub trait AsDescriptor {
  /// Converts a reference to this resource into a cloned [`Descriptor`].
  fn to_descriptor(&self) -> Descriptor;
}

impl<T: AsResource + ?Sized> AsDescriptor for T {
  #[inline]
  fn to_descriptor(&self) -> Descriptor {
    Descriptor::Os(self.as_resource().clone())
  }
}

impl AsDescriptor for DirectResource {
  #[inline]
  fn to_descriptor(&self) -> Descriptor {
    Descriptor::Direct(self.clone())
  }
}

impl AsDescriptor for &DirectResource {
  #[inline]
  fn to_descriptor(&self) -> Descriptor {
    Descriptor::Direct((*self).clone())
  }
}

impl AsDescriptor for Descriptor {
  #[inline]
  fn to_descriptor(&self) -> Descriptor {
    self.clone()
  }
}

impl AsDescriptor for &Descriptor {
  #[inline]
  fn to_descriptor(&self) -> Descriptor {
    (*self).clone()
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn a_weak_resource_names_only_its_own_resource() {
    let first = Resource::stdout();
    let weak = first.downgrade();
    assert!(weak.is(&first));
    assert!(weak.is(&first.clone()), "a clone is the same resource");
    // Another resource for the same descriptor is another resource.
    let second = Resource::stdout();
    assert!(!weak.is(&second));
    // Once the first is gone, nothing that is made after it is it, even
    // where it reuses everything the first had.
    drop(first);
    let third = Resource::stdout();
    assert!(!weak.is(&third));
  }

  #[test]
  fn test_stdout() {
    let stdout = Resource::stdout();
    assert_eq!(stdout.count(), 1);

    // Cloning should increase count
    let clone = stdout.clone();
    assert_eq!(stdout.count(), 2);
    assert_eq!(clone.count(), 2);

    // Dropping clone should decrease count
    drop(clone);
    assert_eq!(stdout.count(), 1);

    // Borrowed: dropping it must not close the process stdout.
    drop(stdout);
    assert!(!Resource::stdout().will_close());
    assert!(!Resource::stdin().will_close());
    assert!(!Resource::stderr().will_close());
    assert!(!Resource::cwd().will_close());
    assert!(!Resource::invalid().will_close());
  }

  #[test]
  fn test_stderr() {
    let stderr = Resource::stderr();
    assert_eq!(stderr.count(), 1);

    let clone = stderr.clone();
    assert_eq!(stderr.count(), 2);

    drop(clone);
    assert_eq!(stderr.count(), 1);

    drop(stderr);
  }

  #[test]
  fn test_stdin() {
    let stdin = Resource::stdin();
    assert_eq!(stdin.count(), 1);

    let clone = stdin.clone();
    assert_eq!(stdin.count(), 2);

    drop(clone);
    assert_eq!(stdin.count(), 1);

    drop(stdin);
  }

  #[test]
  #[cfg_attr(miri, ignore = "needs a real backend")]
  fn dropping_stdout_leaves_the_process_stream_open() {
    drop(Resource::stdout());
    // Duplicating fails with a bad-descriptor error if the stream was
    // closed. A platform with no way to duplicate says so instead.
    if let Err(error) = Resource::stdout().try_duplicate() {
      assert_eq!(error.kind(), io::ErrorKind::Unsupported);
    }
  }

  #[test]
  #[cfg_attr(not(panic = "unwind"), ignore = "catches a panic")]
  fn invalid_resource_is_not_a_borrowable_descriptor() {
    let invalid = Resource::invalid();
    #[cfg(any(unix, target_os = "wasi"))]
    {
      use std::os::fd::AsRawFd;
      assert_eq!(invalid.as_raw_fd(), -1);
    }
    let panicked = std::panic::catch_unwind(|| {
      #[cfg(any(unix, target_os = "wasi"))]
      {
        use std::os::fd::AsFd;
        let _ = invalid.as_fd();
      }
      #[cfg(windows)]
      {
        use std::os::windows::io::AsHandle;
        let _ = invalid.as_handle();
      }
    });
    assert!(panicked.is_err());
  }

  #[test]
  fn test_std_streams_are_independent() {
    // Each call should return an independent resource
    let stdout1 = Resource::stdout();
    let stdout2 = Resource::stdout();

    // They should be separate resources (different Arc instances)
    assert_eq!(stdout1.count(), 1);
    assert_eq!(stdout2.count(), 1);

    drop(stdout1);
    // stdout2 should still be valid
    assert_eq!(stdout2.count(), 1);
  }

  #[test]
  fn direct_resource_os_fallback_properties() {
    let direct = DirectResource::from_os(Resource::stdout());
    assert!(!direct.is_direct());
    assert_eq!(direct.count(), 1);
    assert!(!direct.will_close());
    assert!(direct.as_os_resource().is_some());
    assert_eq!(direct.fixed_slot(), None);
    assert!(direct.take_fixed_for_close().is_none());
  }

  #[derive(Default)]
  struct SlotLog {
    released: Vec<FixedSlot>,
    closed: Vec<FixedSlot>,
  }

  struct SlotBackend(std::rc::Rc<std::cell::RefCell<SlotLog>>);

  impl crate::backend::DirectFdBackend for SlotBackend {
    fn alloc_slot(&mut self) -> Option<FixedSlot> {
      None
    }
    fn release_slot(&mut self, slot: FixedSlot) {
      self.0.borrow_mut().released.push(slot);
    }
    fn schedule_close(&mut self, slot: FixedSlot) {
      self.0.borrow_mut().closed.push(slot);
    }
    fn start_create(
      &mut self,
      op: crate::backend::Queued<'_>,
      _: FixedSlot,
      _: &mut crate::alloc::Arena,
      _: &mut crate::backend::Done<'_>,
    ) -> crate::backend::Started {
      op.refuse(-1)
    }
    fn start_close(
      &mut self,
      pending: crate::backend::PendingOp,
      _: FixedSlot,
      _: &mut crate::backend::Done<'_>,
    ) -> crate::backend::Started {
      pending.refuse(-1)
    }
  }

  impl crate::backend::IoBackend for SlotBackend {
    fn init(&mut self, _: usize) -> io::Result<()> {
      Ok(())
    }
    fn resource_close(&self) -> ResourceClose {
      ResourceClose::noop()
    }
    fn start(
      &mut self,
      op: crate::backend::Queued<'_>,
      _: &mut crate::alloc::Arena,
      _: &mut crate::backend::Done<'_>,
    ) -> crate::backend::Started {
      op.refuse(-1)
    }
    fn cancel(
      &mut self,
      _: crate::backend::OpKey,
      _: &mut crate::backend::Done<'_>,
    ) {
    }
    fn wait(
      &mut self,
      _: Option<std::time::Duration>,
      _: &mut crate::backend::Done<'_>,
    ) -> io::Result<()> {
      Ok(())
    }
    fn direct_fds(
      &mut self,
    ) -> Option<&mut dyn crate::backend::DirectFdBackend> {
      Some(self)
    }
  }

  #[test]
  fn direct_resource_fixed_slot_lifecycle() {
    use std::cell::RefCell;
    use std::rc::Rc;

    use crate::Lio;
    use crate::api::op::Completion;

    // SAFETY: synthetic fixed slots for testing lifecycle accounting.
    let s3 = unsafe { FixedSlot::from_raw(3) };
    // SAFETY: synthetic fixed slots for testing lifecycle accounting.
    let s4 = unsafe { FixedSlot::from_raw(4) };
    // SAFETY: synthetic fixed slots for testing lifecycle accounting.
    let s5 = unsafe { FixedSlot::from_raw(5) };
    // SAFETY: synthetic fixed slots for testing lifecycle accounting.
    let s6 = unsafe { FixedSlot::from_raw(6) };
    // SAFETY: synthetic fixed slots for testing lifecycle accounting.
    let s7 = unsafe { FixedSlot::from_raw(7) };

    let log = Rc::new(RefCell::new(SlotLog::default()));
    let lio = Lio::new_with_backend(SlotBackend(Rc::clone(&log)), 2).unwrap();
    let other_lio = Lio::new_with_backend(
      SlotBackend(Rc::new(RefCell::new(SlotLog::default()))),
      2,
    )
    .unwrap();

    let opened = DirectResource::from_fixed_slot(s3, lio.downgrade());
    assert!(opened.is_direct());
    assert_eq!(opened.fixed_slot(), Some(s3));
    assert_eq!(opened.fixed_slot_for(&lio).unwrap(), Some(s3));
    assert_eq!(
      opened.fixed_slot_for(&other_lio).unwrap_err().kind(),
      io::ErrorKind::InvalidInput
    );
    assert!(opened.as_os_resource().is_none());
    assert!(opened.will_close());
    let clone = opened.clone();
    assert_eq!(opened.count(), 2);
    assert!(!opened.will_close());
    assert!(clone.take_fixed_for_close().is_none());
    assert_eq!(opened.count(), 1);
    drop(opened);
    assert_eq!(log.borrow().closed, vec![s3]);

    let pending = DirectResource::pending_chain_slot(s4, lio.downgrade());
    assert!(!pending.will_close());
    drop(pending);
    assert_eq!(log.borrow().released, vec![s4]);

    let kept_ok = DirectResource::pending_chain_slot(s5, lio.downgrade());
    kept_ok.record_chain_open(&Completion::new(0));
    let kept_ok = kept_ok.into_kept().unwrap();
    let Err(foreign_err) = kept_ok.clone().take_fixed_for_close_on(&other_lio)
    else {
      panic!("expected foreign Lio rejection");
    };
    assert_eq!(foreign_err.kind(), io::ErrorKind::InvalidInput);
    let Ok(Some((slot, _))) = kept_ok.take_fixed_for_close_on(&lio) else {
      panic!("expected owned fixed slot");
    };
    assert_eq!(slot, s5);
    assert_eq!(log.borrow().closed, vec![s3]);

    let kept_err = DirectResource::pending_chain_slot(s6, lio.downgrade());
    kept_err.record_chain_open(&Completion::new(-2));
    let err = kept_err.into_kept().unwrap_err();
    assert_eq!(err.raw_os_error(), Some(2));
    assert_eq!(log.borrow().released, vec![s4, s6]);

    let chain_closed = DirectResource::pending_chain_slot(s7, lio.downgrade());
    chain_closed.record_chain_open(&Completion::new(0));
    chain_closed.finish_chain_close(&Completion::new(0));
    assert_eq!(
      chain_closed.fixed_slot_for(&lio).unwrap_err().kind(),
      io::ErrorKind::InvalidInput
    );
    drop(chain_closed);
    assert_eq!(log.borrow().released, vec![s4, s6, s7]);
    assert_eq!(log.borrow().closed, vec![s3]);
  }
}
