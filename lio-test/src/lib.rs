//! Test support crate for `lio` and crates that implement compatible
//! low-level I/O contracts.
//!
//! [`test_io_backend!`] validates a backend against the deterministic
//! `IoBackend` contract.

#[macro_export]
macro_rules! test_io_backend {
  ($backend_ctor:expr) => {
    lio_test::test_io_backend!(lio, $backend_ctor);
  };
  ($lio:ident, $backend_ctor:expr) => {
    use $lio as __lio_test_lio;
    use std::{
      env,
      ffi::CStr,
      fs, mem,
      path::PathBuf,
      thread,
      time::{Duration, Instant, SystemTime},
    };
    #[cfg(unix)]
    use std::os::{
      fd::{FromRawFd, IntoRawFd, RawFd},
      unix::net::{UnixListener, UnixStream},
    };
    #[cfg(windows)]
    use std::os::windows::io::{
      FromRawHandle, FromRawSocket, IntoRawHandle, IntoRawSocket, RawHandle,
    };

    use __lio_test_lio::{
      ErrorKind, Handle, HandleOsExt,
      alloc::AllocHandle,
      api::{
        FileMode, FileStat, FileTime, FileTimeUpdate, LinkKind, NetAddr,
        OpenFlags, ReadDirBuf, ReadFlags, RecvFlags, SendFlags, SockDomain,
        SockProto, SockType, UnlinkKind, WriteFlags,
      },
      backend::{
        Checked, Completions, Cqe, FILE_OFFSET_MAX, IoBackend, OpId, PathOrFd,
        RawHandle as LioRawHandle, Submission, SysOp,
      },
      buf::{BufSlice, BufSliceMut},
    };

    #[derive(Debug)]
    struct DoneOp(Cqe);

    impl DoneOp {
      fn registration_id(&self) -> u64 {
        u64::from(self.0.id.0)
      }

      fn is_cancelled(&self) -> bool {
        matches!(self.0.result, Err(e) if e.kind() == ErrorKind::Cancelled)
      }

      fn result(&self) -> isize {
        match self.0.result {
          Ok(n) => n as isize,
          Err(e) => match e.raw_os_error() {
            Some(code) => -(code as isize),
            None => -1,
          },
        }
      }
    }

    struct Harness<B: IoBackend> {
      checked: Checked<B>,
      ready: Vec<Cqe, AllocHandle>,
    }

    impl<B: IoBackend> Harness<B> {
      fn new(inner: B) -> Self {
        Self {
          checked: Checked::new(inner),
          ready: Vec::new_in(__lio_test_lio::alloc::global()),
        }
      }

      fn init(&mut self, cap: usize) -> __lio_test_lio::Result<()> {
        self.checked.init(cap, __lio_test_lio::alloc::global())
      }

      fn push(&mut self, id: u64, op: SysOp<'_>) {
        let sub = Submission::new(OpId(id as u32), op);
        self
          .checked
          .submit(std::slice::from_ref(&sub), &mut Completions::new(&mut self.ready))
          .unwrap();
      }

      fn cancel(&mut self, id: u64) {
        self
          .checked
          .cancel(OpId(id as u32), &mut Completions::new(&mut self.ready));
      }

      fn wait(&mut self, timeout: Option<Duration>) -> Vec<DoneOp> {
        if self.ready.is_empty() || timeout == Some(Duration::ZERO) {
          self
            .checked
            .wait(timeout, &mut Completions::new(&mut self.ready))
            .unwrap();
        }
        let out = self.ready.iter().copied().map(DoneOp).collect();
        self.ready.clear();
        out
      }
    }

    impl<B: IoBackend> Drop for Harness<B> {
      fn drop(&mut self) {
        if std::thread::panicking() {
          self.checked.poison();
        }
      }
    }

    fn new_backend() -> Harness<impl IoBackend> {
      Harness::new($backend_ctor)
    }

    fn assert_exact_result(completed: &DoneOp, id: u64, expected: isize) {
      assert_eq!(completed.registration_id(), id);
      assert_eq!(
        completed.result(),
        expected,
        "unexpected raw result for registration {}",
        id
      );
    }

    fn wait_completions(
      backend: &mut Harness<impl IoBackend>,
      timeout: Option<Duration>,
    ) -> Vec<DoneOp> {
      backend.wait(timeout)
    }

    #[test]
    fn init_and_empty_wait() {
      let mut backend = new_backend();
      backend.init(64).unwrap();

      let completed = wait_completions(&mut backend, Some(Duration::ZERO));
      assert!(
        completed.is_empty(),
        "backend returned completions without submitted operations"
      );
    }

    #[test]
    fn zero_timeout_wait_never_blocks() {
      let mut backend = new_backend();
      backend.init(64).unwrap();

      let start = Instant::now();
      let completed = wait_completions(&mut backend, Some(Duration::ZERO));
      let elapsed = start.elapsed();

      assert!(
        completed.is_empty(),
        "zero-timeout wait without work must be empty"
      );
      assert!(
        elapsed < Duration::from_millis(200),
        "wait(Duration::ZERO) blocked for {:?}",
        elapsed
      );
    }

    #[test]
    fn wait_none_blocks_until_completion() {
      let mut backend = new_backend();
      backend.init(64).unwrap();

      let (read_res, write_res) = socket_pair();
      let payload = *b"wake";
      let mut buf = [0_u8; 4];
      let mut slice = [BufSliceMut::from_slice(&mut buf)];

      backend.push(
        3,
        SysOp::Read {
          fd: read_res.target(),
          bufs: &mut slice,
          offset: None,
          flags: ReadFlags::empty(),
        },
      );

      let writer = thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(20));
        let wrote = send_raw(write_res, &payload);
        assert_eq!(wrote, payload.len() as isize);
      });

      let start = Instant::now();
      let completed = wait_completions(&mut backend, None);
      let elapsed = start.elapsed();

      assert_eq!(completed.len(), 1);
      assert_exact_result(&completed[0], 3, payload.len() as isize);
      assert!(
        elapsed >= Duration::from_millis(5),
        "wait(None) returned too early to have actually blocked: {:?}",
        elapsed
      );

      writer.join().unwrap();
    }

    #[test]
    fn a_wait_with_nothing_pushed_reports_nothing() {
      let mut backend = new_backend();
      backend.init(64).unwrap();

      let completed = wait_completions(&mut backend, Some(Duration::ZERO));
      assert!(
        completed.is_empty(),
        "a wait with nothing pushed must not create completions"
      );
    }

    #[test]
    fn a_push_can_produce_an_immediate_completion_without_pending_work() {
      let mut backend = new_backend();
      backend.init(64).unwrap();

      let invalid_fd = invalid_fd_handle();
      let mut slice = [BufSliceMut::empty()];

      backend.push(
        9,
        SysOp::Read {
          fd: invalid_fd.target(),
          bufs: &mut slice,
          offset: Some(u64::MAX),
          flags: ReadFlags::empty(),
        },
      );

      let completed = wait_completions(&mut backend, Some(Duration::ZERO));
      assert_eq!(
        completed.len(),
        1,
        "push-produced completion must be surfaced on the next wait()"
      );
      assert_exact_result(&completed[0], 9, expect::INVAL);

      let completed = wait_completions(&mut backend, Some(Duration::ZERO));
      assert!(
        completed.is_empty(),
        "push-produced completion must not be replayed on later wait() calls"
      );
    }

    #[test]
    #[should_panic(expected = "Checked: OpId")]
    fn pushing_more_than_capacity_panics() {
      let mut backend = new_backend();
      backend.init(1).unwrap();

      backend.push(0, SysOp::Nop);
      backend.push(1, SysOp::Nop);
    }

    #[allow(dead_code)]
    mod expect {
      #[cfg(unix)]
      mod codes {
        pub const BADF: i32 = libc::EBADF;
        pub const BADF_SOCKET: i32 = libc::EBADF;
        pub const INVAL: i32 = libc::EINVAL;
        pub const INVAL_SOCKET: i32 = libc::EINVAL;
        pub const NOTSUP: i32 = libc::ENOTSUP;
        pub const NOENT: i32 = libc::ENOENT;
        pub const EXIST: i32 = libc::EEXIST;
        pub const CONNECT_MISSING: i32 = libc::ENOENT;
        pub const SPAWN_MISSING: i32 = libc::ENOENT;
      }

      #[cfg(windows)]
      mod codes {
        pub const BADF: i32 = 6;
        pub const BADF_SOCKET: i32 = 10038;
        pub const INVAL: i32 = 87;
        pub const INVAL_SOCKET: i32 = 10022;
        pub const NOTSUP: i32 = 50;
        pub const NOENT: i32 = 2;
        pub const EXIST: i32 = 183;
        pub const CONNECT_MISSING: i32 = 10061;
        pub const SPAWN_MISSING: i32 = 3;
      }

      pub const fn neg(code: i32) -> isize {
        -(code as isize)
      }

      pub const BADF: isize = neg(codes::BADF);
      pub const BADF_SOCKET: isize = neg(codes::BADF_SOCKET);
      pub const INVAL: isize = neg(codes::INVAL);
      pub const INVAL_SOCKET: isize = neg(codes::INVAL_SOCKET);
      pub const NOTSUP: isize = neg(codes::NOTSUP);
      pub const NOENT: isize = neg(codes::NOENT);
      pub const EXIST: isize = neg(codes::EXIST);
      pub const CONNECT_MISSING: isize = neg(codes::CONNECT_MISSING);
      pub const SPAWN_MISSING: isize = neg(codes::SPAWN_MISSING);
    }

    fn own_raw(raw: isize) -> Handle {
      #[cfg(unix)]
      // SAFETY: the backend hands out a fresh descriptor the test now owns.
      return Handle::from_owned_fd(unsafe {
        std::os::fd::OwnedFd::from_raw_fd(raw as RawFd)
      });
      #[cfg(windows)]
      // SAFETY: the backend hands out a fresh handle the test now owns.
      return Handle::from_owned_handle(unsafe {
        std::os::windows::io::OwnedHandle::from_raw_handle(raw as RawHandle)
      });
    }

    fn close_raw(raw: isize) {
      drop(own_raw(raw));
    }

    #[cfg(unix)]
    type RawPeer = std::os::fd::OwnedFd;
    #[cfg(windows)]
    type RawPeer = std::os::windows::io::OwnedSocket;

    #[cfg(unix)]
    fn send_payload(res: &Handle, payload: &[u8]) -> isize {
      let fd = res.try_as_raw_fd().unwrap();
      // SAFETY: `fd` is a live socket and `payload` is readable.
      unsafe { libc::send(fd, payload.as_ptr().cast(), payload.len(), 0) }
    }

    #[cfg(windows)]
    fn send_payload(res: &Handle, payload: &[u8]) -> isize {
      use std::io::Write;
      let raw = res.try_as_raw_handle().unwrap();
      // SAFETY: `res` owns the socket; `ManuallyDrop` keeps it open.
      let mut stream = mem::ManuallyDrop::new(unsafe {
        std::net::TcpStream::from_raw_socket(raw as u64)
      });
      match stream.write(payload) {
        Ok(n) => n as isize,
        Err(err) => -(err.raw_os_error().unwrap_or(0) as isize),
      }
    }

    #[cfg(unix)]
    fn send_raw(peer: RawPeer, payload: &[u8]) -> isize {
      use std::os::fd::AsRawFd;
      // SAFETY: `peer` is a live socket and `payload` is readable.
      unsafe { libc::send(peer.as_raw_fd(), payload.as_ptr().cast(), payload.len(), 0) }
    }

    #[cfg(windows)]
    fn send_raw(peer: RawPeer, payload: &[u8]) -> isize {
      use std::io::Write;
      use std::os::windows::io::AsRawSocket;
      // SAFETY: `peer` owns the socket; `ManuallyDrop` keeps it open.
      let mut stream = mem::ManuallyDrop::new(unsafe {
        std::net::TcpStream::from_raw_socket(peer.as_raw_socket())
      });
      match stream.write(payload) {
        Ok(n) => n as isize,
        Err(err) => -(err.raw_os_error().unwrap_or(0) as isize),
      }
    }

    #[cfg(unix)]
    fn recv_payload(res: &Handle, buf: &mut [u8]) -> isize {
      let fd = res.try_as_raw_fd().unwrap();
      // SAFETY: `fd` is a live socket and `buf` is writable.
      unsafe { libc::recv(fd, buf.as_mut_ptr().cast(), buf.len(), 0) }
    }

    #[cfg(windows)]
    fn recv_payload(res: &Handle, buf: &mut [u8]) -> isize {
      use std::io::Read;
      let raw = res.try_as_raw_handle().unwrap();
      // SAFETY: `res` owns the socket; `ManuallyDrop` keeps it open.
      let mut stream = mem::ManuallyDrop::new(unsafe {
        std::net::TcpStream::from_raw_socket(raw as u64)
      });
      match stream.read(buf) {
        Ok(n) => n as isize,
        Err(err) => -(err.raw_os_error().unwrap_or(0) as isize),
      }
    }

    #[cfg(unix)]
    fn socket_pair() -> (Handle, RawPeer) {
      let mut fds = [0; 2];
      // SAFETY: `fds` points to two writable integers for `socketpair` to fill.
      let rc = unsafe {
        libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, fds.as_mut_ptr())
      };
      assert_eq!(rc, 0, "socketpair() failed: {}", std::io::Error::last_os_error());
      for &fd in &fds {
        set_nonblocking(fd);
      }
      // SAFETY: `socketpair` created two fresh owned descriptors.
      let peer = unsafe { std::os::fd::OwnedFd::from_raw_fd(fds[1]) };
      (own_raw(fds[0] as isize), peer)
    }

    #[cfg(windows)]
    fn socket_pair() -> (Handle, RawPeer) {
      let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
      let client =
        std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
      let (server, _) = listener.accept().unwrap();
      client.set_nodelay(true).unwrap();
      server.set_nodelay(true).unwrap();
      (
        own_raw(server.into_raw_socket() as isize),
        std::os::windows::io::OwnedSocket::from(client),
      )
    }

    fn socket_pair_handles() -> (Handle, Handle) {
      let (read_h, peer) = socket_pair();
      #[cfg(unix)]
      let peer_h = Handle::from_owned_fd(peer);
      #[cfg(windows)]
      let peer_h = Handle::from_owned_socket(peer);
      (read_h, peer_h)
    }

    #[cfg(unix)]
    fn set_nonblocking(fd: RawFd) {
      // SAFETY: `fd` is a live descriptor in these tests.
      let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
      assert!(flags >= 0, "fcntl(F_GETFL) failed: {}", std::io::Error::last_os_error());
      // SAFETY: `fd` is a live descriptor in these tests.
      let rc = unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) };
      assert_eq!(rc, 0, "fcntl(F_SETFL, O_NONBLOCK) failed: {}", std::io::Error::last_os_error());
    }

    fn unique_name(prefix: &str) -> String {
      let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .expect("system time before UNIX epoch")
        .as_nanos();
      let mut name = format!("lio-{}-{:x}-{:x}", prefix, std::process::id(), now);
      name.truncate(40);
      name
    }

    fn unix_socket_path(prefix: &str) -> PathBuf {
      let mut path = env::temp_dir();
      path.push(unique_name(prefix));
      let mut idx = 0u32;
      while path.exists() {
        path.set_file_name(format!("{}-{:x}", unique_name(prefix), idx));
        idx += 1;
      }
      assert!(
        path.as_os_str().len() < 104,
        "unix socket test path too long: {}",
        path.display()
      );
      path
    }

    fn temp_path(prefix: &str) -> PathBuf {
      let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .expect("system time before UNIX epoch")
        .as_nanos();
      let mut path = env::temp_dir();
      path.push(format!("lio-{}-{:x}-{:x}", prefix, std::process::id(), now));
      path
    }

    fn unix_net_addr(path: &std::path::Path) -> NetAddr {
      NetAddr::unix(path.as_os_str().as_encoded_bytes())
        .expect("path too long for unix socket test")
    }

    #[cfg(unix)]
    fn unix_stream_socket() -> Handle {
      // SAFETY: plain socket creation.
      let fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0) };
      assert!(fd >= 0, "socket() failed: {}", std::io::Error::last_os_error());
      set_nonblocking(fd);
      own_raw(fd as isize)
    }

    #[cfg(windows)]
    fn windows_stream_socket(family: u16) -> Handle {
      use windows_sys::Win32::Networking::WinSock as ws;
      drop(std::net::UdpSocket::bind("127.0.0.1:0"));
      // SAFETY: plain socket creation.
      let socket = unsafe {
        ws::WSASocketW(
          family as i32,
          ws::SOCK_STREAM,
          0,
          std::ptr::null(),
          0,
          ws::WSA_FLAG_OVERLAPPED | ws::WSA_FLAG_NO_HANDLE_INHERIT,
        )
      };
      assert_ne!(
        socket,
        ws::INVALID_SOCKET,
        "WSASocketW failed: {}",
        std::io::Error::last_os_error()
      );
      own_raw(socket as isize)
    }

    #[cfg(windows)]
    fn unix_stream_socket() -> Handle {
      windows_stream_socket(windows_sys::Win32::Networking::WinSock::AF_UNIX)
    }

    struct LocalListener {
      #[cfg(unix)]
      path: PathBuf,
      #[cfg(unix)]
      listener: Option<UnixListener>,
      #[cfg(windows)]
      listener: Option<std::net::TcpListener>,
      #[cfg(windows)]
      addr: std::net::SocketAddr,
    }

    impl LocalListener {
      #[cfg(unix)]
      fn new(prefix: &str) -> Self {
        let path = unix_socket_path(prefix);
        fs::remove_file(&path).ok();
        let listener = UnixListener::bind(&path).unwrap();
        Self { path, listener: Some(listener) }
      }

      #[cfg(windows)]
      fn new(_prefix: &str) -> Self {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        Self { listener: Some(listener), addr }
      }

      fn resource(&mut self) -> Handle {
        let listener = self.listener.take().expect("listener already taken");
        listener.set_nonblocking(true).unwrap();
        #[cfg(unix)]
        return own_raw(listener.into_raw_fd() as isize);
        #[cfg(windows)]
        return own_raw(listener.into_raw_socket() as isize);
      }

      fn addr(&self) -> NetAddr {
        #[cfg(unix)]
        return unix_net_addr(&self.path);
        #[cfg(windows)]
        return NetAddr::from(self.addr);
      }

      fn client_socket(&self) -> Handle {
        #[cfg(unix)]
        return unix_stream_socket();
        #[cfg(windows)]
        return windows_stream_socket(
          windows_sys::Win32::Networking::WinSock::AF_INET,
        );
      }

      fn spawn_client(&self) -> thread::JoinHandle<()> {
        #[cfg(unix)]
        let target = self.path.clone();
        #[cfg(windows)]
        let target = self.addr;
        thread::spawn(move || {
          #[cfg(unix)]
          drop(UnixStream::connect(&target).unwrap());
          #[cfg(windows)]
          drop(std::net::TcpStream::connect(target).unwrap());
        })
      }

      fn spawn_acceptor(&mut self) -> thread::JoinHandle<()> {
        let listener = self.listener.take().expect("listener already taken");
        thread::spawn(move || {
          let (stream, _) = listener.accept().unwrap();
          drop(stream);
        })
      }
    }

    #[cfg(unix)]
    impl Drop for LocalListener {
      fn drop(&mut self) {
        fs::remove_file(&self.path).ok();
      }
    }

    fn open_dir(path: &std::path::Path) -> Handle {
      #[cfg(unix)]
      let dir = fs::File::open(path).unwrap();
      #[cfg(windows)]
      let dir = {
        use std::os::windows::fs::OpenOptionsExt;
        fs::OpenOptions::new()
          .read(true)
          .custom_flags(0x0200_0000)
          .open(path)
          .unwrap()
      };
      #[cfg(unix)]
      return own_raw(dir.into_raw_fd() as isize);
      #[cfg(windows)]
      return own_raw(dir.into_raw_handle() as isize);
    }

    fn open_file_rw(path: &std::path::Path) -> Handle {
      let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .unwrap();
      #[cfg(unix)]
      return own_raw(file.into_raw_fd() as isize);
      #[cfg(windows)]
      return own_raw(file.into_raw_handle() as isize);
    }

    fn c_path(path: &std::path::Path) -> std::ffi::CString {
      std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap()
    }

    fn symlink_file(target: &std::path::Path, link: &std::path::Path) {
      #[cfg(unix)]
      std::os::unix::fs::symlink(target, link).unwrap();
      #[cfg(windows)]
      std::os::windows::fs::symlink_file(target, link).unwrap();
    }

    fn reap_child(pid: isize) {
      #[cfg(unix)]
      // SAFETY: the pid comes from the backend and is waited on exactly once.
      unsafe {
        libc::waitpid(pid as libc::pid_t, std::ptr::null_mut(), 0);
      }
      #[cfg(windows)]
      let _ = pid;
    }

    fn wait_for_single_completion(backend: &mut Harness<impl IoBackend>) -> DoneOp {
      for _ in 0..500 {
        let completed =
          wait_completions(backend, Some(Duration::from_millis(10)));
        if let Some(first) = completed.into_iter().next() {
          return first;
        }
      }
      panic!("backend did not produce a completion within the expected timeout");
    }

    fn invalid_fd_handle() -> Handle {
      Handle::invalid()
    }

    fn wait_for_positive_completion(
      backend: &mut Harness<impl IoBackend>,
    ) -> DoneOp {
      let completed = wait_for_single_completion(backend);
      assert!(
        completed.result() > 0,
        "expected a positive completion result, got {}",
        completed.result()
      );
      completed
    }

    mod pipe {
      use super::*;
      use std::io::Write;

      fn pipe() -> (Handle, std::io::PipeWriter) {
        let (reader, writer) = std::io::pipe().expect("pipe() failed");
        #[cfg(unix)]
        let reader = own_raw(reader.into_raw_fd() as isize);
        #[cfg(windows)]
        let reader = own_raw(reader.into_raw_handle() as isize);
        (reader, writer)
      }

      #[test]
      fn read_without_data_does_not_block_the_loop() {
        let mut backend = new_backend();
        backend.init(64).unwrap();

        let (reader, mut writer) = pipe();
        let mut buf = [0_u8; 4];
        let mut slice = [BufSliceMut::from_slice(&mut buf)];

        backend.push(
          5,
          SysOp::Read {
            fd: reader.target(),
            bufs: &mut slice,
            offset: None,
            flags: ReadFlags::empty(),
          },
        );

        let start = Instant::now();
        let completed = wait_completions(&mut backend, Some(Duration::ZERO));
        assert!(completed.is_empty(), "read on an empty pipe must stay pending");
        assert!(
          start.elapsed() < Duration::from_millis(500),
          "wait blocked on an empty pipe for {:?}",
          start.elapsed()
        );

        writer.write_all(b"pipe").unwrap();
        let completed = wait_for_single_completion(&mut backend);
        assert_exact_result(&completed, 5, 4);
        assert_eq!(&buf, b"pipe");
      }
    }

    mod cancel {
      use super::*;

      fn drain_for(
        backend: &mut Harness<impl IoBackend>,
        period: Duration,
      ) -> Vec<DoneOp> {
        let deadline = Instant::now() + period;
        let mut all = Vec::new();
        while Instant::now() < deadline {
          all.extend(wait_completions(backend, Some(Duration::from_millis(10))));
        }
        all
      }

      #[test]
      fn cancel_finishes_a_pending_recv_exactly_once() {
        let mut backend = new_backend();
        backend.init(64).unwrap();

        let (read_res, write_res) = socket_pair_handles();
        let mut buf = [0_u8; 4];
        {
          let mut bufs = [BufSliceMut::from_slice(&mut buf)];
          backend.push(
            7,
            SysOp::Recv {
              fd: read_res.target(),
              bufs: &mut bufs,
              from: None,
              flags: RecvFlags::empty(),
            },
          );
          assert!(
            wait_completions(&mut backend, Some(Duration::ZERO)).is_empty(),
            "recv without data must stay pending"
          );

          backend.cancel(7);
          let completed = wait_for_single_completion(&mut backend);
          assert_eq!(completed.registration_id(), 7);
          assert!(completed.is_cancelled(), "got {completed:?}");
          assert!(completed.result() < 0, "got {completed:?}");

          assert_eq!(send_payload(&write_res, b"late"), 4);
          let extra = drain_for(&mut backend, Duration::from_millis(100));
          assert!(extra.is_empty(), "cancelled op completed again: {extra:?}");
        }
        assert_eq!(buf, [0; 4], "a cancelled recv must not fill its buffer");
      }

      #[test]
      fn cancel_right_after_push_completes_the_op() {
        let mut backend = new_backend();
        backend.init(64).unwrap();

        let (read_res, _write_res) = socket_pair_handles();
        let mut buf = [0_u8; 4];
        let mut bufs = [BufSliceMut::from_slice(&mut buf)];
        backend.push(
          8,
          SysOp::Recv {
            fd: read_res.target(),
            bufs: &mut bufs,
            from: None,
            flags: RecvFlags::empty(),
          },
        );
        backend.cancel(8);

        let completed = wait_for_single_completion(&mut backend);
        assert_eq!(completed.registration_id(), 8);
        assert!(completed.is_cancelled(), "got {completed:?}");
        assert!(completed.result() < 0, "got {completed:?}");
        let extra = drain_for(&mut backend, Duration::from_millis(50));
        assert!(extra.is_empty(), "cancelled op completed again: {extra:?}");
      }

      #[test]
      fn cancelling_until_reported_reports_every_op_exactly_once() {
        let mut backend = new_backend();
        backend.init(64).unwrap();

        let (read_res, _write_res) = socket_pair_handles();
        let (mut first, mut second) = ([0_u8; 4], [0_u8; 4]);
        let mut first_bufs = [BufSliceMut::from_slice(&mut first)];
        let mut second_bufs = [BufSliceMut::from_slice(&mut second)];
        backend.push(
          1,
          SysOp::Recv {
            fd: read_res.target(),
            bufs: &mut first_bufs,
            from: None,
            flags: RecvFlags::empty(),
          },
        );
        backend.push(
          2,
          SysOp::Recv {
            fd: read_res.target(),
            bufs: &mut second_bufs,
            from: None,
            flags: RecvFlags::empty(),
          },
        );
        backend.push(3, SysOp::Nop);

        let mut reported: Vec<u64> = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(5);
        while reported.len() < 3 {
          assert!(Instant::now() < deadline, "only {reported:?} were reported");
          for id in [1, 2, 3] {
            if !reported.contains(&id) {
              backend.cancel(id);
            }
          }
          let done =
            wait_completions(&mut backend, Some(Duration::from_millis(10)));
          reported.extend(done.iter().map(DoneOp::registration_id));
        }
        reported.sort_unstable();
        assert_eq!(reported, [1, 2, 3]);
        let extra = drain_for(&mut backend, Duration::from_millis(50));
        assert!(extra.is_empty(), "an op was reported again: {extra:?}");
        assert_eq!((first, second), ([0; 4], [0; 4]));
      }

      #[test]
      fn cancel_of_an_unknown_id_is_ignored() {
        let mut backend = new_backend();
        backend.init(64).unwrap();

        backend.cancel(63);
        backend.push(9, SysOp::Nop);
        let completed = wait_for_single_completion(&mut backend);
        assert_exact_result(&completed, 9, 0);
        let extra = drain_for(&mut backend, Duration::from_millis(50));
        assert!(extra.is_empty(), "unexpected completions: {extra:?}");
      }
    }

    mod nop {
      use super::*;

      #[test]
      fn nop_produces_immediate_success_completion() {
        let mut backend = new_backend();
        backend.init(64).unwrap();

        backend.push(40, SysOp::Nop);

        let completed = wait_completions(&mut backend, Some(Duration::ZERO));
        assert_eq!(completed.len(), 1, "nop must complete immediately");
        assert_exact_result(&completed[0], 40, 0);

        let completed = wait_completions(&mut backend, Some(Duration::ZERO));
        assert!(
          completed.is_empty(),
          "SysOp::Nop completion must not be replayed on later wait() calls"
        );
      }
    }

    mod read {
      use super::*;

      #[test]
      fn success_reports_raw_result_and_id() {
        let mut backend = new_backend();
        backend.init(64).unwrap();

        let (read_res, write_res) = socket_pair_handles();
        let payload = *b"read";
        let mut buf = [0_u8; 4];
        let wrote = send_payload(&write_res, &payload);
        assert_eq!(wrote, payload.len() as isize);

        let mut total = 0usize;
        let mut id = 10_u64;
        while total < payload.len() {
          let mut slice = [BufSliceMut::from_slice(&mut buf[total..])];
          backend.push(
            id,
            SysOp::Read {
              fd: read_res.target(),
              bufs: &mut slice,
              offset: None,
              flags: ReadFlags::empty(),
            },
          );

          let completed = wait_for_positive_completion(&mut backend);
          assert_eq!(completed.registration_id(), id);
          let n = completed.result() as usize;
          assert!(n <= payload.len() - total);
          total += n;
          id += 1;
        }

        assert_eq!(total, payload.len());
        assert_eq!(&buf, &payload);
      }

      #[test]
      fn pending_then_success() {
        let mut backend = new_backend();
        backend.init(64).unwrap();

        let (read_res, write_res) = socket_pair_handles();
        let payload = *b"late";
        let mut buf = [0_u8; 4];
        let mut slice = [BufSliceMut::from_slice(&mut buf)];

        backend.push(
          20,
          SysOp::Read {
            fd: read_res.target(),
            bufs: &mut slice,
            offset: None,
            flags: ReadFlags::empty(),
          },
        );

        assert!(wait_completions(&mut backend, Some(Duration::ZERO)).is_empty());
        assert!(wait_completions(&mut backend, Some(Duration::ZERO)).is_empty());

        let wrote = send_payload(&write_res, &payload);
        assert_eq!(wrote, payload.len() as isize);

        let completed = wait_for_positive_completion(&mut backend);
        assert_eq!(completed.registration_id(), 20);
        let mut total = completed.result() as usize;

        let mut id = 21_u64;
        while total < payload.len() {
          let mut tail = [BufSliceMut::from_slice(&mut buf[total..])];
          backend.push(
            id,
            SysOp::Read {
              fd: read_res.target(),
              bufs: &mut tail,
              offset: None,
              flags: ReadFlags::empty(),
            },
          );
          let completed = wait_for_positive_completion(&mut backend);
          assert_eq!(completed.registration_id(), id);
          let n = completed.result() as usize;
          assert!(n <= payload.len() - total);
          total += n;
          id += 1;
        }

        assert_eq!(total, payload.len());
        assert_eq!(&buf, &payload);
      }

      #[test]
      fn deferred_completion_is_delivered_exactly_once() {
        let mut backend = new_backend();
        backend.init(64).unwrap();

        let (read_res, write_res) = socket_pair_handles();
        let payload = *b"once";
        let mut buf = [0_u8; 4];
        let mut slice = [BufSliceMut::from_slice(&mut buf)];

        backend.push(
          41,
          SysOp::Read {
            fd: read_res.target(),
            bufs: &mut slice,
            offset: None,
            flags: ReadFlags::empty(),
          },
        );

        assert!(wait_completions(&mut backend, Some(Duration::ZERO)).is_empty());

        let wrote = send_payload(&write_res, &payload);
        assert_eq!(wrote, payload.len() as isize);

        let completed = wait_for_single_completion(&mut backend);
        assert_exact_result(&completed, 41, payload.len() as isize);
        assert_eq!(&buf, &payload);

        for _ in 0..3 {
          let completed = wait_completions(&mut backend, Some(Duration::ZERO));
          assert!(completed.is_empty());
        }
      }

      #[test]
      fn vectored_success_reports_total_byte_count() {
        let mut backend = new_backend();
        backend.init(64).unwrap();

        let (read_res, write_res) = socket_pair_handles();
        let payload = *b"vector";
        let wrote = send_payload(&write_res, &payload);
        assert_eq!(wrote, payload.len() as isize);
        let mut left = [0_u8; 3];
        let mut right = [0_u8; 3];
        let mut total = 0usize;
        let mut id = 30_u64;
        while total < payload.len() {
          let left_written = total.min(left.len());
          let right_written = total.saturating_sub(left.len()).min(right.len());
          let mut bufs = [
            BufSliceMut::from_slice(&mut left[left_written..]),
            BufSliceMut::from_slice(&mut right[right_written..]),
          ];
          backend.push(
            id,
            SysOp::Read {
              fd: read_res.target(),
              bufs: &mut bufs,
              offset: None,
              flags: ReadFlags::empty(),
            },
          );

          let completed = wait_for_positive_completion(&mut backend);
          assert_eq!(completed.registration_id(), id);
          let n = completed.result() as usize;
          assert!(n <= payload.len() - total);
          total += n;
          id += 1;
        }

        assert_eq!(total, payload.len());
        assert_eq!(&left, b"vec");
        assert_eq!(&right, b"tor");
      }

      #[test]
      fn eof_reports_zero() {
        let mut backend = new_backend();
        backend.init(64).unwrap();

        let (read_res, write_res) = socket_pair_handles();
        let mut buf = [0_u8; 4];
        let mut slice = [BufSliceMut::from_slice(&mut buf)];

        backend.push(
          55,
          SysOp::Read {
            fd: read_res.target(),
            bufs: &mut slice,
            offset: None,
            flags: ReadFlags::empty(),
          },
        );
        drop(write_res);

        let completed = wait_for_single_completion(&mut backend);
        assert_exact_result(&completed, 55, 0);
      }

      #[test]
      fn invalid_fd_reports_ebadf() {
        let mut backend = new_backend();
        backend.init(64).unwrap();

        let mut buf = [0_u8; 4];
        let mut slice = [BufSliceMut::from_slice(&mut buf)];

        backend.push(
          47,
          SysOp::Read {
            fd: invalid_fd_handle().target(),
            bufs: &mut slice,
            offset: None,
            flags: ReadFlags::empty(),
          },
        );

        let completed = wait_for_single_completion(&mut backend);
        assert_exact_result(&completed, 47, expect::BADF);
      }

      #[test]
      fn invalid_offset_reports_einval() {
        let mut backend = new_backend();
        backend.init(64).unwrap();

        let (read_res, _write_res) = socket_pair_handles();
        let mut buf = [0_u8; 4];

        for (id, offset) in [(19, i64::MAX as u64 + 1), (20, u64::MAX)] {
          let mut slice = [BufSliceMut::from_slice(&mut buf)];
          backend.push(
            id,
            SysOp::Read {
              fd: read_res.target(),
              bufs: &mut slice,
              offset: Some(offset),
              flags: ReadFlags::empty(),
            },
          );

          let completed = wait_completions(&mut backend, Some(Duration::ZERO));
          assert_eq!(completed.len(), 1);
          assert_exact_result(&completed[0], id, expect::INVAL);
        }
      }
    }

    mod write {
      use super::*;

      #[test]
      fn success_reports_raw_result_and_id() {
        let mut backend = new_backend();
        backend.init(64).unwrap();

        let (read_res, write_res) = socket_pair_handles();
        let payload = *b"writ";
        let mut total = 0usize;
        let mut id = 14_u64;
        while total < payload.len() {
          let slice = [BufSlice::new(&payload[total..])];
          backend.push(
            id,
            SysOp::Write {
              fd: write_res.target(),
              bufs: &slice,
              offset: None,
              flags: WriteFlags::empty(),
            },
          );

          let completed = wait_for_positive_completion(&mut backend);
          assert_eq!(completed.registration_id(), id);
          let n = completed.result() as usize;
          assert!(n <= payload.len() - total);
          total += n;
          id += 1;
        }

        assert_eq!(total, payload.len());
        let mut buf = [0_u8; 4];
        let n = recv_payload(&read_res, &mut buf);
        assert_eq!(n, payload.len() as isize);
        assert_eq!(&buf, &payload);
      }

      #[test]
      fn vectored_success_reports_total_byte_count() {
        let mut backend = new_backend();
        backend.init(64).unwrap();

        let (read_res, write_res) = socket_pair_handles();
        let left = *b"vec";
        let right = *b"tor";
        let mut total = 0usize;
        let mut id = 16_u64;
        while total < 6 {
          let left_done = total.min(left.len());
          let right_done = total.saturating_sub(left.len()).min(right.len());
          let bufs = [
            BufSlice::new(&left[left_done..]),
            BufSlice::new(&right[right_done..]),
          ];
          backend.push(
            id,
            SysOp::Write {
              fd: write_res.target(),
              bufs: &bufs,
              offset: None,
              flags: WriteFlags::empty(),
            },
          );

          let completed = wait_for_positive_completion(&mut backend);
          assert_eq!(completed.registration_id(), id);
          let n = completed.result() as usize;
          assert!(n <= 6 - total);
          total += n;
          id += 1;
        }

        assert_eq!(total, 6);
        let mut buf = [0_u8; 6];
        let n = recv_payload(&read_res, &mut buf);
        assert_eq!(n, 6);
        assert_eq!(&buf, b"vector");
      }

      #[test]
      fn invalid_fd_reports_ebadf() {
        let mut backend = new_backend();
        backend.init(64).unwrap();

        let payload = *b"err!";
        let slice = [BufSlice::new(&payload)];
        backend.push(
          48,
          SysOp::Write {
            fd: invalid_fd_handle().target(),
            bufs: &slice,
            offset: None,
            flags: WriteFlags::empty(),
          },
        );

        let completed = wait_for_single_completion(&mut backend);
        assert_exact_result(&completed, 48, expect::BADF);
      }

      #[test]
      fn invalid_offset_reports_einval() {
        let mut backend = new_backend();
        backend.init(64).unwrap();

        let (_read_res, write_res) = socket_pair_handles();
        let payload = *b"arg!";
        let slice = [BufSlice::new(&payload)];

        for (id, offset) in [(22, i64::MAX as u64 + 1), (23, u64::MAX)] {
          backend.push(
            id,
            SysOp::Write {
              fd: write_res.target(),
              bufs: &slice,
              offset: Some(offset),
              flags: WriteFlags::empty(),
            },
          );

          let completed = wait_for_single_completion(&mut backend);
          assert_exact_result(&completed, id, expect::INVAL);
        }
      }

      #[test]
      fn append_flag_writes_at_end_or_reports_enotsup() {
        let mut backend = new_backend();
        backend.init(64).unwrap();

        let path = temp_path("write-append");
        fs::write(&path, b"head").unwrap();
        let file = fs::OpenOptions::new().write(true).open(&path).unwrap();
        #[cfg(unix)]
        let file = own_raw(file.into_raw_fd() as isize);
        #[cfg(windows)]
        let file = own_raw(file.into_raw_handle() as isize);
        let payload = *b"tail";
        let slice = [BufSlice::new(&payload)];

        backend.push(
          24,
          SysOp::Write {
            fd: file.target(),
            bufs: &slice,
            offset: Some(0),
            flags: WriteFlags::APPEND,
          },
        );

        let completed = wait_for_single_completion(&mut backend);
        if completed.result() != expect::NOTSUP {
          assert_exact_result(&completed, 24, payload.len() as isize);
          assert_eq!(fs::read(&path).unwrap(), b"headtail");
        }
        fs::remove_file(path).ok();
      }
    }

    mod recv {
      use super::*;

      #[test]
      fn success_reports_raw_result_and_id() {
        let mut backend = new_backend();
        backend.init(64).unwrap();

        let (read_res, write_res) = socket_pair_handles();
        let payload = *b"pong";
        let wrote = send_payload(&write_res, &payload);
        assert_eq!(wrote, payload.len() as isize);

        let mut buf = [0_u8; 4];
        let mut total = 0usize;
        let mut id = 12_u64;
        while total < payload.len() {
          let mut bufs = [BufSliceMut::from_slice(&mut buf[total..])];
          backend.push(
            id,
            SysOp::Recv {
              fd: read_res.target(),
              bufs: &mut bufs,
              from: None,
              flags: RecvFlags::empty(),
            },
          );

          let completed = wait_for_positive_completion(&mut backend);
          assert_eq!(completed.registration_id(), id);
          let n = completed.result() as usize;
          assert!(n <= payload.len() - total);
          total += n;
          id += 1;
        }
        assert_eq!(total, payload.len());
        assert_eq!(&buf, &payload);
      }

      #[test]
      fn peek_leaves_data_queued() {
        let mut backend = new_backend();
        backend.init(64).unwrap();

        let (read_res, write_res) = socket_pair_handles();
        let payload = *b"peek";
        let wrote = send_payload(&write_res, &payload);
        assert_eq!(wrote, payload.len() as isize);

        let mut peeked = [0_u8; 4];
        let mut bufs = [BufSliceMut::from_slice(&mut peeked)];

        backend.push(
          47,
          SysOp::Recv {
            fd: read_res.target(),
            bufs: &mut bufs,
            from: None,
            flags: RecvFlags::PEEK,
          },
        );

        let completed = wait_for_positive_completion(&mut backend);
        assert_eq!(completed.registration_id(), 47);
        let n = completed.result() as usize;
        assert!(n <= payload.len());
        assert_eq!(&peeked[..n], &payload[..n]);

        let mut buf = [0_u8; 4];
        let n = recv_payload(&read_res, &mut buf);
        assert_eq!(n, payload.len() as isize);
        assert_eq!(&buf, &payload);
      }

      #[test]
      fn pending_then_success() {
        let mut backend = new_backend();
        backend.init(64).unwrap();

        let (read_res, write_res) = socket_pair_handles();
        let payload = *b"wait";
        let mut buf = [0_u8; 4];
        let mut bufs = [BufSliceMut::from_slice(&mut buf)];

        backend.push(
          26,
          SysOp::Recv {
            fd: read_res.target(),
            bufs: &mut bufs,
            from: None,
            flags: RecvFlags::empty(),
          },
        );

        assert!(wait_completions(&mut backend, Some(Duration::ZERO)).is_empty());
        assert!(wait_completions(&mut backend, Some(Duration::ZERO)).is_empty());

        let wrote = send_payload(&write_res, &payload);
        assert_eq!(wrote, payload.len() as isize);

        let completed = wait_for_positive_completion(&mut backend);
        assert_eq!(completed.registration_id(), 26);
        let mut total = completed.result() as usize;

        let mut id = 27_u64;
        while total < payload.len() {
          let mut tail = [BufSliceMut::from_slice(&mut buf[total..])];
          backend.push(
            id,
            SysOp::Recv {
              fd: read_res.target(),
              bufs: &mut tail,
              from: None,
              flags: RecvFlags::empty(),
            },
          );
          let completed = wait_for_positive_completion(&mut backend);
          assert_eq!(completed.registration_id(), id);
          let n = completed.result() as usize;
          assert!(n <= payload.len() - total);
          total += n;
          id += 1;
        }

        assert_eq!(total, payload.len());
        assert_eq!(&buf, &payload);
      }

      #[test]
      fn deferred_completion_is_delivered_exactly_once() {
        let mut backend = new_backend();
        backend.init(64).unwrap();

        let (read_res, write_res) = socket_pair_handles();
        let payload = *b"once";
        let mut buf = [0_u8; 4];
        let mut bufs = [BufSliceMut::from_slice(&mut buf)];

        backend.push(
          42,
          SysOp::Recv {
            fd: read_res.target(),
            bufs: &mut bufs,
            from: None,
            flags: RecvFlags::empty(),
          },
        );

        assert!(wait_completions(&mut backend, Some(Duration::ZERO)).is_empty());

        let wrote = send_payload(&write_res, &payload);
        assert_eq!(wrote, payload.len() as isize);

        let completed = wait_for_single_completion(&mut backend);
        assert_exact_result(&completed, 42, payload.len() as isize);
        assert_eq!(&buf, &payload);

        for _ in 0..3 {
          let completed = wait_completions(&mut backend, Some(Duration::ZERO));
          assert!(completed.is_empty());
        }
      }

      #[test]
      fn vectored_success_reports_total_byte_count() {
        let mut backend = new_backend();
        backend.init(64).unwrap();

        let (read_res, write_res) = socket_pair_handles();
        let payload = *b"vector";
        let wrote = send_payload(&write_res, &payload);
        assert_eq!(wrote, payload.len() as isize);

        let mut left = [0_u8; 3];
        let mut right = [0_u8; 3];
        let mut total = 0usize;
        let mut id = 35_u64;
        while total < payload.len() {
          let left_done = total.min(left.len());
          let right_done = total.saturating_sub(left.len()).min(right.len());
          let mut bufs = [
            BufSliceMut::from_slice(&mut left[left_done..]),
            BufSliceMut::from_slice(&mut right[right_done..]),
          ];
          backend.push(
            id,
            SysOp::Recv {
              fd: read_res.target(),
              bufs: &mut bufs,
              from: None,
              flags: RecvFlags::empty(),
            },
          );

          let completed = wait_for_positive_completion(&mut backend);
          assert_eq!(completed.registration_id(), id);
          let n = completed.result() as usize;
          assert!(n <= payload.len() - total);
          total += n;
          id += 1;
        }

        assert_eq!(total, payload.len());
        assert_eq!(&left, b"vec");
        assert_eq!(&right, b"tor");
      }

      #[test]
      fn eof_reports_zero() {
        let mut backend = new_backend();
        backend.init(64).unwrap();

        let (read_res, write_res) = socket_pair_handles();
        let mut buf = [0_u8; 4];
        let mut bufs = [BufSliceMut::from_slice(&mut buf)];

        backend.push(
          57,
          SysOp::Recv {
            fd: read_res.target(),
            bufs: &mut bufs,
            from: None,
            flags: RecvFlags::empty(),
          },
        );
        drop(write_res);

        let completed = wait_for_single_completion(&mut backend);
        assert_exact_result(&completed, 57, 0);
      }

      #[test]
      fn invalid_fd_reports_ebadf() {
        let mut backend = new_backend();
        backend.init(64).unwrap();

        let mut buf = [0_u8; 4];
        let mut bufs = [BufSliceMut::from_slice(&mut buf)];

        backend.push(
          49,
          SysOp::Recv {
            fd: invalid_fd_handle().target(),
            bufs: &mut bufs,
            from: None,
            flags: RecvFlags::empty(),
          },
        );

        let completed = wait_for_single_completion(&mut backend);
        assert_exact_result(&completed, 49, expect::BADF_SOCKET);
      }
    }

    mod send {
      use super::*;

      #[test]
      fn success_reports_raw_result_and_id() {
        let mut backend = new_backend();
        backend.init(64).unwrap();

        let (read_res, write_res) = socket_pair_handles();
        let payload = *b"ping";
        let mut total = 0usize;
        let mut id = 11_u64;
        while total < payload.len() {
          let bufs = [BufSlice::new(&payload[total..])];
          backend.push(
            id,
            SysOp::Send {
              fd: write_res.target(),
              bufs: &bufs,
              to: None,
              flags: SendFlags::empty(),
            },
          );

          let completed = wait_for_positive_completion(&mut backend);
          assert_eq!(completed.registration_id(), id);
          let n = completed.result() as usize;
          assert!(n <= payload.len() - total);
          total += n;
          id += 1;
        }

        assert_eq!(total, payload.len());
        let mut buf = [0_u8; 4];
        let n = recv_payload(&read_res, &mut buf);
        assert_eq!(n, payload.len() as isize);
        assert_eq!(&buf, &payload);
      }

      #[test]
      fn vectored_success_reports_total_byte_count() {
        let mut backend = new_backend();
        backend.init(64).unwrap();

        let (read_res, write_res) = socket_pair_handles();
        let left = *b"vec";
        let right = *b"tor";
        let mut total = 0usize;
        let mut id = 18_u64;
        while total < 6 {
          let left_done = total.min(left.len());
          let right_done = total.saturating_sub(left.len()).min(right.len());
          let bufs = [
            BufSlice::new(&left[left_done..]),
            BufSlice::new(&right[right_done..]),
          ];
          backend.push(
            id,
            SysOp::Send {
              fd: write_res.target(),
              bufs: &bufs,
              to: None,
              flags: SendFlags::empty(),
            },
          );

          let completed = wait_for_positive_completion(&mut backend);
          assert_eq!(completed.registration_id(), id);
          let n = completed.result() as usize;
          assert!(n <= 6 - total);
          total += n;
          id += 1;
        }

        assert_eq!(total, 6);
        let mut buf = [0_u8; 6];
        let n = recv_payload(&read_res, &mut buf);
        assert_eq!(n, 6);
        assert_eq!(&buf, b"vector");
      }

      #[test]
      fn invalid_fd_reports_ebadf() {
        let mut backend = new_backend();
        backend.init(64).unwrap();

        let payload = *b"oops";
        let bufs = [BufSlice::new(&payload)];

        backend.push(
          50,
          SysOp::Send {
            fd: invalid_fd_handle().target(),
            bufs: &bufs,
            to: None,
            flags: SendFlags::empty(),
          },
        );

        let completed = wait_for_single_completion(&mut backend);
        assert_exact_result(&completed, 50, expect::BADF_SOCKET);
      }
    }

    mod accept {
      use super::*;

      #[test]
      fn success_reports_success_and_id() {
        let mut backend = new_backend();
        backend.init(64).unwrap();

        let mut listener = LocalListener::new("accept-ok");
        let listener_res = listener.resource();
        let mut peer = None;

        backend.push(
          52,
          SysOp::Accept { fd: listener_res.target(), peer: Some((&mut peer).into()) },
        );

        let client = listener.spawn_client();

        let completed = wait_for_single_completion(&mut backend);
        assert_eq!(completed.registration_id(), 52);
        assert!(completed.result() >= 0, "got {}", completed.result());

        client.join().unwrap();
        close_raw(completed.result());
      }

      #[test]
      fn pending_then_success() {
        let mut backend = new_backend();
        backend.init(64).unwrap();

        let mut listener = LocalListener::new("accept-pending");
        let listener_res = listener.resource();
        let mut peer = None;

        backend.push(
          58,
          SysOp::Accept { fd: listener_res.target(), peer: Some((&mut peer).into()) },
        );

        assert!(wait_completions(&mut backend, Some(Duration::ZERO)).is_empty());

        let client = listener.spawn_client();

        let completed = wait_for_single_completion(&mut backend);
        assert_eq!(completed.registration_id(), 58);
        assert!(completed.result() >= 0, "got {}", completed.result());

        client.join().unwrap();
        close_raw(completed.result());
      }

      #[test]
      fn invalid_fd_reports_ebadf() {
        let mut backend = new_backend();
        backend.init(64).unwrap();

        let mut peer = None;
        backend.push(
          51,
          SysOp::Accept {
            fd: invalid_fd_handle().target(),
            peer: Some((&mut peer).into()),
          },
        );

        let completed = wait_for_single_completion(&mut backend);
        assert_exact_result(&completed, 51, expect::BADF_SOCKET);
      }
    }

    mod connect {
      use super::*;

      #[test]
      fn missing_path_reports_enoent() {
        let mut backend = new_backend();
        backend.init(64).unwrap();

        let path = unix_socket_path("connect");
        fs::remove_file(&path).ok();

        let client_res = unix_stream_socket();
        let addr = unix_net_addr(&path);

        backend.push(46, SysOp::Connect { fd: client_res.target(), addr });

        let completed = wait_completions(&mut backend, Some(Duration::ZERO));
        assert_eq!(completed.len(), 1);
        assert_exact_result(&completed[0], 46, expect::CONNECT_MISSING);
      }

      #[test]
      fn success_reports_zero_and_id() {
        let mut backend = new_backend();
        backend.init(64).unwrap();

        let mut listener = LocalListener::new("connect-ok");
        let acceptor = listener.spawn_acceptor();
        let client_res = listener.client_socket();
        let addr = listener.addr();

        backend.push(53, SysOp::Connect { fd: client_res.target(), addr });

        let completed = wait_for_single_completion(&mut backend);
        assert_exact_result(&completed, 53, 0);

        acceptor.join().unwrap();
      }

      #[test]
      fn invalid_fd_reports_ebadf() {
        let mut backend = new_backend();
        backend.init(64).unwrap();

        let path = unix_socket_path("connect-ebadf");
        let addr = unix_net_addr(&path);

        backend.push(
          59,
          SysOp::Connect { fd: invalid_fd_handle().target(), addr },
        );

        let completed = wait_for_single_completion(&mut backend);
        assert_exact_result(&completed, 59, expect::BADF_SOCKET);
      }

      #[test]
      fn immediate_completion_is_surfaced_on_next_wait() {
        let mut backend = new_backend();
        backend.init(64).unwrap();

        let path = unix_socket_path("connect-immediate");
        fs::remove_file(&path).ok();

        let client_res = unix_stream_socket();
        let addr = unix_net_addr(&path);

        backend.push(63, SysOp::Connect { fd: client_res.target(), addr });

        let completed = wait_completions(&mut backend, Some(Duration::ZERO));
        assert_eq!(completed.len(), 1);
        assert_exact_result(&completed[0], 63, expect::CONNECT_MISSING);
      }
    }

    mod socket {
      use super::*;

      #[test]
      fn success_reports_nonnegative_fd_and_id() {
        let mut backend = new_backend();
        backend.init(64).unwrap();

        backend.push(
          19,
          SysOp::Socket {
            domain: SockDomain::IPV4,
            ty: SockType::STREAM,
            proto: SockProto::DEFAULT,
          },
        );

        let completed = wait_for_single_completion(&mut backend);
        assert_eq!(completed.registration_id(), 19);
        assert!(completed.result() >= 0, "got {}", completed.result());
        close_raw(completed.result());
      }

      #[test]
      fn invalid_combo_reports_einval() {
        let mut backend = new_backend();
        backend.init(64).unwrap();

        backend.push(
          29,
          SysOp::Socket {
            domain: SockDomain::UNIX,
            ty: SockType::STREAM,
            proto: SockProto::TCP,
          },
        );

        let completed = wait_for_single_completion(&mut backend);
        assert_exact_result(&completed, 29, expect::INVAL_SOCKET);
      }
    }

    mod openat {
      use super::*;

      #[test]
      fn success_reports_nonnegative_fd_and_id() {
        let mut backend = new_backend();
        backend.init(64).unwrap();

        let path = temp_path("openat-ok");
        fs::write(&path, b"hello").unwrap();
        let cpath = c_path(&path);

        backend.push(
          30,
          SysOp::OpenAt {
            dir: LioRawHandle::CWD,
            path: &cpath,
            flags: OpenFlags::READ,
            mode: FileMode::empty(),
          },
        );

        let completed = wait_for_single_completion(&mut backend);
        assert_eq!(completed.registration_id(), 30);
        assert!(completed.result() >= 0, "got {}", completed.result());
        close_raw(completed.result());
        fs::remove_file(path).ok();
      }

      #[test]
      fn missing_path_reports_enoent() {
        let mut backend = new_backend();
        backend.init(64).unwrap();

        let path = temp_path("openat-missing");
        let cpath = c_path(&path);

        backend.push(
          31,
          SysOp::OpenAt {
            dir: LioRawHandle::CWD,
            path: &cpath,
            flags: OpenFlags::READ,
            mode: FileMode::empty(),
          },
        );

        let completed = wait_for_single_completion(&mut backend);
        assert_exact_result(&completed, 31, expect::NOENT);
      }

      #[cfg(unix)]
      #[test]
      fn nofollow_refuses_a_link_and_opens_a_file() {
        let mut backend = new_backend();
        backend.init(64).unwrap();

        let path = temp_path("openat-nofollow");
        let link = temp_path("openat-nofollow-link");
        fs::write(&path, b"hello").unwrap();
        std::os::unix::fs::symlink(&path, &link).unwrap();
        let how = OpenFlags::READ | OpenFlags::NOFOLLOW;
        let clink = c_path(&link);
        let cfile = c_path(&path);

        backend.push(
          32,
          SysOp::OpenAt {
            dir: LioRawHandle::CWD,
            path: &clink,
            flags: how,
            mode: FileMode::empty(),
          },
        );
        let completed = wait_for_single_completion(&mut backend);
        assert_eq!(completed.registration_id(), 32);
        assert!(completed.result() < 0, "got {}", completed.result());

        backend.push(
          33,
          SysOp::OpenAt {
            dir: LioRawHandle::CWD,
            path: &cfile,
            flags: how,
            mode: FileMode::empty(),
          },
        );
        let completed = wait_for_single_completion(&mut backend);
        assert_eq!(completed.registration_id(), 33);
        assert!(completed.result() >= 0, "got {}", completed.result());
        close_raw(completed.result());
        fs::remove_file(link).ok();
        fs::remove_file(path).ok();
      }
    }

    mod stat {
      use super::*;

      #[test]
      fn success_reports_zero_and_fills_metadata() {
        let mut backend = new_backend();
        backend.init(64).unwrap();

        let path = temp_path("stat-ok");
        fs::write(&path, b"hello").unwrap();
        let cpath = c_path(&path);
        let mut out = FileStat::zeroed();

        backend.push(
          32,
          SysOp::Stat {
            target: PathOrFd::Path {
              dir: LioRawHandle::CWD,
              path: &cpath,
              follow_symlinks: true,
            },
            out: (&mut out).into(),
          },
        );

        let completed = wait_for_single_completion(&mut backend);
        assert_exact_result(&completed, 32, 0);
        assert!(out.is_file());
        assert_eq!(out.len(), 5);
        assert!(out.dev.is_some());
        assert!(out.ino.is_some());
        assert!(out.accessed.is_some());
        assert!(out.modified.is_some());
        assert!(out.changed.is_some());
        fs::remove_file(path).ok();
      }

      #[test]
      fn hard_links_share_dev_and_ino() {
        let mut backend = new_backend();
        backend.init(64).unwrap();

        let original = temp_path("stat-hardlink-orig");
        let link = temp_path("stat-hardlink-link");
        let distinct = temp_path("stat-hardlink-other");
        fs::write(&original, b"abc").unwrap();
        fs::hard_link(&original, &link).unwrap();
        fs::write(&distinct, b"xyz").unwrap();
        let corig = c_path(&original);
        let clink = c_path(&link);
        let cdist = c_path(&distinct);

        let mut stat_a = FileStat::zeroed();
        let mut stat_b = FileStat::zeroed();
        let mut stat_c = FileStat::zeroed();

        backend.push(
          35,
          SysOp::Stat {
            target: PathOrFd::Path {
              dir: LioRawHandle::CWD,
              path: &corig,
              follow_symlinks: true,
            },
            out: (&mut stat_a).into(),
          },
        );
        assert_exact_result(&wait_for_single_completion(&mut backend), 35, 0);

        backend.push(
          36,
          SysOp::Stat {
            target: PathOrFd::Path {
              dir: LioRawHandle::CWD,
              path: &clink,
              follow_symlinks: true,
            },
            out: (&mut stat_b).into(),
          },
        );
        assert_exact_result(&wait_for_single_completion(&mut backend), 36, 0);

        backend.push(
          37,
          SysOp::Stat {
            target: PathOrFd::Path {
              dir: LioRawHandle::CWD,
              path: &cdist,
              follow_symlinks: true,
            },
            out: (&mut stat_c).into(),
          },
        );
        assert_exact_result(&wait_for_single_completion(&mut backend), 37, 0);

        assert!(stat_a.dev.is_some());
        assert!(stat_a.ino.is_some());
        assert_eq!(stat_a.dev, stat_b.dev);
        assert_eq!(stat_a.ino, stat_b.ino);
        assert!(stat_a.nlink >= 2);
        assert_ne!((stat_a.dev, stat_a.ino), (stat_c.dev, stat_c.ino));

        fs::remove_file(link).ok();
        fs::remove_file(original).ok();
        fs::remove_file(distinct).ok();
      }

      #[test]
      fn missing_path_reports_enoent() {
        let mut backend = new_backend();
        backend.init(64).unwrap();

        let path = temp_path("stat-missing");
        let cpath = c_path(&path);
        let mut out = FileStat::zeroed();

        backend.push(
          33,
          SysOp::Stat {
            target: PathOrFd::Path {
              dir: LioRawHandle::CWD,
              path: &cpath,
              follow_symlinks: true,
            },
            out: (&mut out).into(),
          },
        );

        let completed = wait_for_single_completion(&mut backend);
        assert_exact_result(&completed, 33, expect::NOENT);
      }

      #[test]
      fn nofollow_reports_symlink_metadata() {
        let mut backend = new_backend();
        backend.init(64).unwrap();

        let target = temp_path("stat-target");
        let link = temp_path("stat-link");
        fs::write(&target, b"hello").unwrap();
        symlink_file(&target, &link);
        let clink = c_path(&link);
        let mut out = FileStat::zeroed();

        backend.push(
          34,
          SysOp::Stat {
            target: PathOrFd::Path {
              dir: LioRawHandle::CWD,
              path: &clink,
              follow_symlinks: false,
            },
            out: (&mut out).into(),
          },
        );

        let completed = wait_for_single_completion(&mut backend);
        assert_exact_result(&completed, 34, 0);
        assert!(out.is_symlink());
        fs::remove_file(link).ok();
        fs::remove_file(target).ok();
      }
    }

    mod fsync {
      use super::*;

      #[test]
      fn fsync_and_fdatasync_succeed_on_regular_file() {
        let mut backend = new_backend();
        backend.init(64).unwrap();

        let path = temp_path("fsync-ok");
        fs::write(&path, b"sync me").unwrap();
        let file = open_file_rw(&path);

        backend.push(1, SysOp::Fsync { fd: file.target(), data_only: false });
        assert_exact_result(&wait_for_single_completion(&mut backend), 1, 0);

        backend.push(2, SysOp::Fsync { fd: file.target(), data_only: true });
        assert_exact_result(&wait_for_single_completion(&mut backend), 2, 0);

        fs::remove_file(path).ok();
      }

      #[test]
      fn invalid_fd_reports_ebadf() {
        let mut backend = new_backend();
        backend.init(64).unwrap();

        backend.push(
          3,
          SysOp::Fsync { fd: invalid_fd_handle().target(), data_only: false },
        );
        assert_exact_result(
          &wait_for_single_completion(&mut backend),
          3,
          expect::BADF,
        );

        backend.push(
          4,
          SysOp::Fsync { fd: invalid_fd_handle().target(), data_only: true },
        );
        assert_exact_result(
          &wait_for_single_completion(&mut backend),
          4,
          expect::BADF,
        );
      }
    }

    mod ftruncate {
      use super::*;

      #[test]
      fn shrink_and_extend_zero_fills() {
        let mut backend = new_backend();
        backend.init(64).unwrap();

        let path = temp_path("ftruncate-ok");
        fs::write(&path, b"abcdef").unwrap();
        let file = open_file_rw(&path);

        backend.push(11, SysOp::Ftruncate { fd: file.target(), len: 2 });
        assert_exact_result(&wait_for_single_completion(&mut backend), 11, 0);
        assert_eq!(fs::read(&path).unwrap(), b"ab");

        backend.push(12, SysOp::Ftruncate { fd: file.target(), len: 5 });
        assert_exact_result(&wait_for_single_completion(&mut backend), 12, 0);
        assert_eq!(fs::read(&path).unwrap(), b"ab\0\0\0");

        fs::remove_file(path).ok();
      }

      #[test]
      fn len_past_max_file_offset_reports_einval() {
        let mut backend = new_backend();
        backend.init(64).unwrap();

        let path = temp_path("ftruncate-inval");
        fs::write(&path, b"keep").unwrap();
        let file = open_file_rw(&path);

        backend.push(
          13,
          SysOp::Ftruncate { fd: file.target(), len: FILE_OFFSET_MAX + 1 },
        );
        assert_exact_result(
          &wait_for_single_completion(&mut backend),
          13,
          expect::INVAL,
        );
        assert_eq!(fs::read(&path).unwrap(), b"keep");

        fs::remove_file(path).ok();
      }

      #[test]
      fn invalid_fd_reports_ebadf() {
        let mut backend = new_backend();
        backend.init(64).unwrap();

        backend.push(
          14,
          SysOp::Ftruncate { fd: invalid_fd_handle().target(), len: 0 },
        );
        assert_exact_result(
          &wait_for_single_completion(&mut backend),
          14,
          expect::BADF,
        );
      }
    }

    mod set_times {
      use super::*;

      #[test]
      fn fd_target_applies_at_omit_and_now() {
        let mut backend = new_backend();
        backend.init(64).unwrap();

        let path = temp_path("set-times-fd");
        fs::write(&path, b"times").unwrap();
        let file = open_file_rw(&path);

        let atime = FileTime::new(1_700_000_010, 0).unwrap();
        let mtime = FileTime::new(1_700_000_020, 0).unwrap();
        backend.push(
          21,
          SysOp::SetTimes {
            target: PathOrFd::Fd(file.target()),
            accessed: FileTimeUpdate::At(atime),
            modified: FileTimeUpdate::At(mtime),
          },
        );
        assert_exact_result(&wait_for_single_completion(&mut backend), 21, 0);

        let mut st = FileStat::zeroed();
        backend.push(
          22,
          SysOp::Stat { target: PathOrFd::Fd(file.target()), out: (&mut st).into() },
        );
        assert_exact_result(&wait_for_single_completion(&mut backend), 22, 0);
        assert_eq!(st.accessed.map(|t| t.secs), Some(atime.secs));
        assert_eq!(st.modified.map(|t| t.secs), Some(mtime.secs));

        backend.push(
          23,
          SysOp::SetTimes {
            target: PathOrFd::Fd(file.target()),
            accessed: FileTimeUpdate::Now,
            modified: FileTimeUpdate::Omit,
          },
        );
        assert_exact_result(&wait_for_single_completion(&mut backend), 23, 0);

        let mut after = FileStat::zeroed();
        backend.push(
          24,
          SysOp::Stat {
            target: PathOrFd::Fd(file.target()),
            out: (&mut after).into(),
          },
        );
        assert_exact_result(&wait_for_single_completion(&mut backend), 24, 0);
        assert_eq!(after.modified.map(|t| t.secs), Some(mtime.secs));
        assert!(after.accessed.is_some_and(|t| t.secs > atime.secs));

        fs::remove_file(path).ok();
      }

      #[test]
      fn path_target_respects_follow_and_nofollow() {
        let mut backend = new_backend();
        backend.init(64).unwrap();

        let target = temp_path("set-times-target");
        let link = temp_path("set-times-link");
        fs::write(&target, b"hello").unwrap();
        symlink_file(&target, &link);
        let ctarget = c_path(&target);
        let clink = c_path(&link);

        let followed_time = FileTime::new(1_700_000_100, 0).unwrap();
        backend.push(
          25,
          SysOp::SetTimes {
            target: PathOrFd::Path {
              dir: LioRawHandle::CWD,
              path: &clink,
              follow_symlinks: true,
            },
            accessed: FileTimeUpdate::At(followed_time),
            modified: FileTimeUpdate::At(followed_time),
          },
        );
        assert_exact_result(&wait_for_single_completion(&mut backend), 25, 0);

        let mut target_stat = FileStat::zeroed();
        backend.push(
          26,
          SysOp::Stat {
            target: PathOrFd::Path {
              dir: LioRawHandle::CWD,
              path: &ctarget,
              follow_symlinks: true,
            },
            out: (&mut target_stat).into(),
          },
        );
        assert_exact_result(&wait_for_single_completion(&mut backend), 26, 0);
        assert_eq!(target_stat.modified.map(|t| t.secs), Some(followed_time.secs));

        let link_time = FileTime::new(1_700_000_200, 0).unwrap();
        backend.push(
          27,
          SysOp::SetTimes {
            target: PathOrFd::Path {
              dir: LioRawHandle::CWD,
              path: &clink,
              follow_symlinks: false,
            },
            accessed: FileTimeUpdate::At(link_time),
            modified: FileTimeUpdate::At(link_time),
          },
        );
        assert_exact_result(&wait_for_single_completion(&mut backend), 27, 0);

        let mut link_stat = FileStat::zeroed();
        backend.push(
          28,
          SysOp::Stat {
            target: PathOrFd::Path {
              dir: LioRawHandle::CWD,
              path: &clink,
              follow_symlinks: false,
            },
            out: (&mut link_stat).into(),
          },
        );
        assert_exact_result(&wait_for_single_completion(&mut backend), 28, 0);
        assert_eq!(link_stat.modified.map(|t| t.secs), Some(link_time.secs));

        let mut target_after = FileStat::zeroed();
        backend.push(
          29,
          SysOp::Stat {
            target: PathOrFd::Path {
              dir: LioRawHandle::CWD,
              path: &ctarget,
              follow_symlinks: true,
            },
            out: (&mut target_after).into(),
          },
        );
        assert_exact_result(&wait_for_single_completion(&mut backend), 29, 0);
        assert_eq!(
          target_after.modified.map(|t| t.secs),
          Some(followed_time.secs)
        );

        fs::remove_file(link).ok();
        fs::remove_file(target).ok();
      }

      #[test]
      fn invalid_nanos_missing_path_and_invalid_fd_report_errors() {
        let mut backend = new_backend();
        backend.init(64).unwrap();

        let bad = FileTimeUpdate::At(FileTime { secs: 0, nanos: 1_000_000_000 });
        backend.push(
          30,
          SysOp::SetTimes {
            target: PathOrFd::Fd(invalid_fd_handle().target()),
            accessed: bad,
            modified: FileTimeUpdate::Omit,
          },
        );
        assert_exact_result(
          &wait_for_single_completion(&mut backend),
          30,
          expect::INVAL,
        );

        backend.push(
          31,
          SysOp::SetTimes {
            target: PathOrFd::Fd(invalid_fd_handle().target()),
            accessed: FileTimeUpdate::Omit,
            modified: bad,
          },
        );
        assert_exact_result(
          &wait_for_single_completion(&mut backend),
          31,
          expect::INVAL,
        );

        let missing = temp_path("set-times-missing");
        let cmissing = c_path(&missing);
        backend.push(
          32,
          SysOp::SetTimes {
            target: PathOrFd::Path {
              dir: LioRawHandle::CWD,
              path: &cmissing,
              follow_symlinks: true,
            },
            accessed: FileTimeUpdate::Now,
            modified: FileTimeUpdate::Now,
          },
        );
        assert_exact_result(
          &wait_for_single_completion(&mut backend),
          32,
          expect::NOENT,
        );

        backend.push(
          33,
          SysOp::SetTimes {
            target: PathOrFd::Fd(invalid_fd_handle().target()),
            accessed: FileTimeUpdate::Now,
            modified: FileTimeUpdate::Now,
          },
        );
        assert_exact_result(
          &wait_for_single_completion(&mut backend),
          33,
          expect::BADF,
        );
      }
    }

    mod readdir {
      use super::*;

      #[test]
      fn success_reports_count_and_fills_entries() {
        let mut backend = new_backend();
        backend.init(64).unwrap();

        let dir = temp_path("readdir-ok");
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("file.txt"), b"hello").unwrap();
        fs::create_dir(dir.join("nested")).unwrap();

        let dir_fd = open_dir(&dir);
        let mut buf =
          ReadDirBuf::with_capacity_in(4096, 32, __lio_test_lio::alloc::global());

        backend.push(
          35,
          SysOp::ReadDir { fd: dir_fd.target(), buf: (&mut buf).into() },
        );

        let completed = wait_for_single_completion(&mut backend);
        assert_exact_result(&completed, 35, 2);
        assert!(buf.iter().any(|entry| entry.name == b"file.txt"));
        assert!(buf.iter().any(|entry| entry.name == b"nested"));
        assert!(buf.iter().all(|entry| entry.name != b"."));
        assert!(buf.iter().all(|entry| entry.name != b".."));

        fs::remove_file(dir.join("file.txt")).ok();
        fs::remove_dir(dir.join("nested")).ok();
        fs::remove_dir(dir).ok();
      }
    }

    mod unlinkat {
      use super::*;

      #[test]
      fn success_reports_zero_and_id() {
        let mut backend = new_backend();
        backend.init(64).unwrap();

        let path = temp_path("unlinkat-ok");
        fs::write(&path, b"hello").unwrap();
        let cpath = c_path(&path);

        backend.push(
          20,
          SysOp::UnlinkAt {
            dir: LioRawHandle::CWD,
            path: &cpath,
            kind: UnlinkKind::File,
          },
        );

        let completed = wait_for_single_completion(&mut backend);
        assert_exact_result(&completed, 20, 0);
        assert!(!path.exists());
      }

      #[test]
      fn missing_path_reports_enoent() {
        let mut backend = new_backend();
        backend.init(64).unwrap();

        let path = temp_path("unlinkat-missing");
        let cpath = c_path(&path);

        backend.push(
          21,
          SysOp::UnlinkAt {
            dir: LioRawHandle::CWD,
            path: &cpath,
            kind: UnlinkKind::File,
          },
        );

        let completed = wait_for_single_completion(&mut backend);
        assert_exact_result(&completed, 21, expect::NOENT);
      }
    }

    mod renameat {
      use super::*;

      #[test]
      fn success_reports_zero_and_id() {
        let mut backend = new_backend();
        backend.init(64).unwrap();

        let source = temp_path("renameat-source");
        let dest = temp_path("renameat-dest");
        fs::write(&source, b"hello").unwrap();
        fs::remove_file(&dest).ok();
        let csrc = c_path(&source);
        let cdst = c_path(&dest);

        backend.push(
          22,
          SysOp::RenameAt {
            old_dir: LioRawHandle::CWD,
            old_path: &csrc,
            new_dir: LioRawHandle::CWD,
            new_path: &cdst,
          },
        );

        let completed = wait_for_single_completion(&mut backend);
        assert_exact_result(&completed, 22, 0);
        assert!(!source.exists());
        assert!(dest.exists());
        fs::remove_file(dest).ok();
      }

      #[test]
      fn missing_source_reports_enoent() {
        let mut backend = new_backend();
        backend.init(64).unwrap();

        let source = temp_path("renameat-missing");
        let dest = temp_path("renameat-target");
        fs::remove_file(&dest).ok();
        let csrc = c_path(&source);
        let cdst = c_path(&dest);

        backend.push(
          23,
          SysOp::RenameAt {
            old_dir: LioRawHandle::CWD,
            old_path: &csrc,
            new_dir: LioRawHandle::CWD,
            new_path: &cdst,
          },
        );

        let completed = wait_for_single_completion(&mut backend);
        assert_exact_result(&completed, 23, expect::NOENT);
      }
    }

    mod mkdirat {
      use super::*;

      #[test]
      fn success_reports_zero_and_id() {
        let mut backend = new_backend();
        backend.init(64).unwrap();

        let path = temp_path("mkdirat-ok");
        fs::remove_dir(&path).ok();
        let cpath = c_path(&path);

        backend.push(
          24,
          SysOp::MkdirAt {
            dir: LioRawHandle::CWD,
            path: &cpath,
            mode: FileMode::from_octal(0o755).unwrap(),
          },
        );

        let completed = wait_for_single_completion(&mut backend);
        assert_exact_result(&completed, 24, 0);
        assert!(path.is_dir());
        fs::remove_dir(path).ok();
      }

      #[test]
      fn existing_path_reports_eexist() {
        let mut backend = new_backend();
        backend.init(64).unwrap();

        let path = temp_path("mkdirat-exists");
        fs::create_dir(&path).unwrap();
        let cpath = c_path(&path);

        backend.push(
          25,
          SysOp::MkdirAt {
            dir: LioRawHandle::CWD,
            path: &cpath,
            mode: FileMode::from_octal(0o755).unwrap(),
          },
        );

        let completed = wait_for_single_completion(&mut backend);
        assert_exact_result(&completed, 25, expect::EXIST);
        fs::remove_dir(path).ok();
      }
    }

    mod linkat {
      use super::*;

      #[test]
      fn hard_link_success_reports_zero_and_id() {
        let mut backend = new_backend();
        backend.init(64).unwrap();

        let source = temp_path("linkat-hard-source");
        let dest = temp_path("linkat-hard-dest");
        fs::write(&source, b"hello").unwrap();
        fs::remove_file(&dest).ok();
        let csrc = c_path(&source);
        let cdst = c_path(&dest);

        backend.push(
          26,
          SysOp::LinkAt {
            kind: LinkKind::Hard,
            source_dir: LioRawHandle::CWD,
            source_path: &csrc,
            new_dir: LioRawHandle::CWD,
            new_path: &cdst,
          },
        );

        let completed = wait_for_single_completion(&mut backend);
        assert_exact_result(&completed, 26, 0);
        assert!(dest.exists());
        fs::remove_file(dest).ok();
        fs::remove_file(source).ok();
      }

      #[test]
      fn soft_link_success_reports_zero_and_id() {
        let mut backend = new_backend();
        backend.init(64).unwrap();

        let source = temp_path("linkat-soft-source");
        let dest = temp_path("linkat-soft-dest");
        fs::write(&source, b"hello").unwrap();
        fs::remove_file(&dest).ok();
        let csrc = c_path(&source);
        let cdst = c_path(&dest);

        backend.push(
          27,
          SysOp::LinkAt {
            kind: LinkKind::Soft,
            source_dir: LioRawHandle::CWD,
            source_path: &csrc,
            new_dir: LioRawHandle::CWD,
            new_path: &cdst,
          },
        );

        let completed = wait_for_single_completion(&mut backend);
        assert_exact_result(&completed, 27, 0);
        assert!(fs::symlink_metadata(&dest).unwrap().file_type().is_symlink());
        fs::remove_file(dest).ok();
        fs::remove_file(source).ok();
      }

      #[test]
      fn hard_link_missing_source_reports_enoent() {
        let mut backend = new_backend();
        backend.init(64).unwrap();

        let source = temp_path("linkat-missing-source");
        let dest = temp_path("linkat-missing-dest");
        fs::remove_file(&dest).ok();
        let csrc = c_path(&source);
        let cdst = c_path(&dest);

        backend.push(
          28,
          SysOp::LinkAt {
            kind: LinkKind::Hard,
            source_dir: LioRawHandle::CWD,
            source_path: &csrc,
            new_dir: LioRawHandle::CWD,
            new_path: &cdst,
          },
        );

        let completed = wait_for_single_completion(&mut backend);
        assert_exact_result(&completed, 28, expect::NOENT);
      }
    }

    mod readlinkat {
      use super::*;

      #[test]
      fn success_reports_target_length_and_id() {
        let mut backend = new_backend();
        backend.init(64).unwrap();

        let target = temp_path("readlinkat-target");
        let link = temp_path("readlinkat-link");
        fs::write(&target, b"hello").unwrap();
        symlink_file(&target, &link);
        let clink = c_path(&link);
        let mut buf = [0_u8; 512];

        backend.push(
          29,
          SysOp::ReadlinkAt {
            dir: LioRawHandle::CWD,
            path: &clink,
            buf: BufSliceMut::from_slice(&mut buf),
          },
        );

        let completed = wait_for_single_completion(&mut backend);
        let expected_bytes = target.as_os_str().as_encoded_bytes();
        assert_exact_result(&completed, 29, expected_bytes.len() as isize);
        assert_eq!(&buf[..expected_bytes.len()], expected_bytes);

        fs::remove_file(link).ok();
        fs::remove_file(target).ok();
      }

      #[test]
      fn missing_path_reports_enoent() {
        let mut backend = new_backend();
        backend.init(64).unwrap();

        let link = temp_path("readlinkat-missing");
        let clink = c_path(&link);
        let mut buf = [0_u8; 64];

        backend.push(
          30,
          SysOp::ReadlinkAt {
            dir: LioRawHandle::CWD,
            path: &clink,
            buf: BufSliceMut::from_slice(&mut buf),
          },
        );

        let completed = wait_for_single_completion(&mut backend);
        assert_exact_result(&completed, 30, expect::NOENT);
      }
    }

    mod getcwd {
      use super::*;

      #[test]
      fn success_reports_cwd_length_and_id() {
        let mut backend = new_backend();
        backend.init(64).unwrap();

        let expected = std::env::current_dir().unwrap().into_os_string();
        let expected_bytes = expected.as_encoded_bytes();
        let mut buf = [0_u8; 4096];

        backend.push(31, SysOp::GetCwd { buf: BufSliceMut::from_slice(&mut buf) });

        let completed = wait_for_single_completion(&mut backend);
        assert_exact_result(&completed, 31, expected_bytes.len() as isize);
        assert_eq!(&buf[..expected_bytes.len()], expected_bytes);
      }

      #[test]
      fn replaces_existing_output() {
        let mut backend = new_backend();
        backend.init(64).unwrap();

        let expected = std::env::current_dir().unwrap().into_os_string();
        let expected_bytes = expected.as_encoded_bytes();
        let mut buf = [b'x'; 4096];

        backend.push(32, SysOp::GetCwd { buf: BufSliceMut::from_slice(&mut buf) });

        let completed = wait_for_single_completion(&mut backend);
        assert_exact_result(&completed, 32, expected_bytes.len() as isize);
        assert_eq!(&buf[..expected_bytes.len()], expected_bytes);
      }
    }

    mod spawn {
      use super::*;

      #[test]
      fn success_reports_positive_pid_and_id() {
        let mut backend = new_backend();
        backend.init(64).unwrap();

        #[cfg(unix)]
        let (prog, args): (&CStr, [&CStr; 3]) =
          (c"/bin/sh", [c"sh", c"-c", c"exit 0"]);
        #[cfg(windows)]
        let (prog, args): (&CStr, [&CStr; 3]) = (
          cr"C:\Windows\System32\cmd.exe",
          [c"cmd", c"/C", c"exit 0"],
        );

        backend.push(
          33,
          SysOp::Spawn { program: prog, args: &args, env: None },
        );

        let completed = wait_for_single_completion(&mut backend);
        assert_eq!(completed.registration_id(), 33);
        assert!(completed.result() > 0);
        reap_child(completed.result());
      }

      #[test]
      fn missing_executable_reports_enoent() {
        let mut backend = new_backend();
        backend.init(64).unwrap();

        let args = [c"spawn-binary"];
        backend.push(
          34,
          SysOp::Spawn {
            program: c"/definitely/missing/spawn-binary",
            args: &args,
            env: None,
          },
        );

        let completed = wait_for_single_completion(&mut backend);
        assert_exact_result(&completed, 34, expect::SPAWN_MISSING);
      }
    }

    mod batching {
      use super::*;

      #[test]
      fn multiple_immediate_completions_are_returned_together() {
        let mut backend = new_backend();
        backend.init(64).unwrap();

        let path = unix_socket_path("batch-connect");
        let addr = unix_net_addr(&path);

        let mut buf = [0_u8; 4];
        let mut slice = [BufSliceMut::from_slice(&mut buf)];

        backend.push(
          60,
          SysOp::Connect { fd: invalid_fd_handle().target(), addr },
        );
        backend.push(
          61,
          SysOp::Read {
            fd: invalid_fd_handle().target(),
            bufs: &mut slice,
            offset: None,
            flags: ReadFlags::empty(),
          },
        );

        let mut completed =
          wait_completions(&mut backend, Some(Duration::ZERO));
        completed.sort_by_key(DoneOp::registration_id);

        assert_eq!(completed.len(), 2);
        assert_exact_result(&completed[0], 60, expect::BADF_SOCKET);
        assert_exact_result(&completed[1], 61, expect::BADF);
      }

      #[test]
      fn wait_buffer_is_cleared_after_consumption() {
        let mut backend = new_backend();
        backend.init(64).unwrap();

        let path = unix_socket_path("buffer-reuse");
        let addr = unix_net_addr(&path);

        backend.push(
          62,
          SysOp::Connect { fd: invalid_fd_handle().target(), addr },
        );

        let completed = wait_completions(&mut backend, Some(Duration::ZERO));
        assert_eq!(completed.len(), 1);
        assert_exact_result(&completed[0], 62, expect::BADF_SOCKET);

        let completed = wait_completions(&mut backend, Some(Duration::ZERO));
        assert!(completed.is_empty());
      }

      #[test]
      fn a_second_wait_does_not_replay_submitted_work() {
        let mut backend = new_backend();
        backend.init(64).unwrap();

        let path = unix_socket_path("wait-idempotent");
        let addr = unix_net_addr(&path);

        backend.push(
          63,
          SysOp::Connect { fd: invalid_fd_handle().target(), addr },
        );

        let completed = wait_completions(&mut backend, Some(Duration::ZERO));
        assert_eq!(completed.len(), 1);
        assert_exact_result(&completed[0], 63, expect::BADF_SOCKET);

        let completed = wait_completions(&mut backend, Some(Duration::ZERO));
        assert!(completed.is_empty());
      }

      #[test]
      fn completions_are_not_duplicated_across_waits() {
        let mut backend = new_backend();
        backend.init(64).unwrap();

        let path = unix_socket_path("no-dup");
        let addr = unix_net_addr(&path);

        backend.push(
          54,
          SysOp::Connect { fd: invalid_fd_handle().target(), addr },
        );

        let completed = wait_completions(&mut backend, Some(Duration::ZERO));
        assert_eq!(completed.len(), 1);
        assert_exact_result(&completed[0], 54, expect::BADF_SOCKET);

        let completed = wait_completions(&mut backend, Some(Duration::ZERO));
        assert!(completed.is_empty());
      }

      #[test]
      fn mixed_pending_batch_completes_each_registration_exactly_once() {
        let mut backend = new_backend();
        backend.init(64).unwrap();

        let (read_a, write_a) = socket_pair_handles();
        let (read_b, write_b) = socket_pair_handles();
        let payload_a = *b"ab";
        let payload_b = *b"cd";
        let mut buf_a = [0_u8; 2];
        let mut buf_b = [0_u8; 2];
        let mut raw_a = [BufSliceMut::from_slice(&mut buf_a)];
        let mut raw_b = [BufSliceMut::from_slice(&mut buf_b)];

        backend.push(
          11,
          SysOp::Read {
            fd: read_a.target(),
            bufs: &mut raw_a,
            offset: None,
            flags: ReadFlags::empty(),
          },
        );
        backend.push(
          12,
          SysOp::Read {
            fd: read_b.target(),
            bufs: &mut raw_b,
            offset: None,
            flags: ReadFlags::empty(),
          },
        );

        assert!(wait_completions(&mut backend, Some(Duration::ZERO)).is_empty());

        assert_eq!(send_payload(&write_a, &payload_a), payload_a.len() as isize);
        assert_eq!(send_payload(&write_b, &payload_b), payload_b.len() as isize);

        let mut seen = std::collections::BTreeMap::new();
        for _ in 0..10 {
          let completed =
            wait_completions(&mut backend, Some(Duration::from_millis(10)));
          for item in completed {
            let previous = seen.insert(item.registration_id(), item.result());
            assert!(previous.is_none());
          }
          if seen.len() == 2 {
            break;
          }
        }

        assert_eq!(seen.len(), 2);
        assert_eq!(seen.get(&11), Some(&(payload_a.len() as isize)));
        assert_eq!(seen.get(&12), Some(&(payload_b.len() as isize)));
        assert_eq!(&buf_a, &payload_a);
        assert_eq!(&buf_b, &payload_b);

        for _ in 0..3 {
          let completed = wait_completions(&mut backend, Some(Duration::ZERO));
          assert!(completed.is_empty());
        }
      }
    }

    mod shared_descriptor {
      use super::*;

      fn collect(
        backend: &mut Harness<impl IoBackend>,
        want: usize,
      ) -> std::collections::BTreeMap<u64, isize> {
        let mut seen = std::collections::BTreeMap::new();
        for _ in 0..200 {
          if seen.len() >= want {
            break;
          }
          for item in wait_completions(backend, Some(Duration::from_millis(10)))
          {
            let previous = seen.insert(item.registration_id(), item.result());
            assert!(previous.is_none());
          }
        }
        seen
      }

      fn assert_quiet(backend: &mut Harness<impl IoBackend>, what: &str) {
        let deadline = Instant::now() + Duration::from_millis(50);
        while Instant::now() < deadline {
          let completed =
            wait_completions(backend, Some(Duration::from_millis(10)));
          assert!(completed.is_empty(), "{what}: {completed:?}");
        }
      }

      #[test]
      fn two_pending_recvs_on_one_socket_each_get_data() {
        let mut backend = new_backend();
        backend.init(64).unwrap();

        let (read_res, write_res) = socket_pair_handles();
        let mut first = [0_u8; 2];
        let mut second = [0_u8; 2];
        {
          let mut first_bufs = [BufSliceMut::from_slice(&mut first)];
          let mut second_bufs = [BufSliceMut::from_slice(&mut second)];
          backend.push(
            21,
            SysOp::Recv {
              fd: read_res.target(),
              bufs: &mut first_bufs,
              from: None,
              flags: RecvFlags::empty(),
            },
          );
          backend.push(
            22,
            SysOp::Recv {
              fd: read_res.target(),
              bufs: &mut second_bufs,
              from: None,
              flags: RecvFlags::empty(),
            },
          );
          assert_quiet(
            &mut backend,
            "two recvs without data must both stay pending",
          );

          assert_eq!(send_payload(&write_res, b"ab"), 2);
          let one = collect(&mut backend, 1);
          assert_eq!(one.len(), 1, "one recv completes: {one:?}");
          assert_quiet(&mut backend, "the other recv has no data yet");

          assert_eq!(send_payload(&write_res, b"cd"), 2);
          let mut both = collect(&mut backend, 1);
          both.extend(one);
          assert_eq!(both.get(&21), Some(&2), "{both:?}");
          assert_eq!(both.get(&22), Some(&2), "{both:?}");
        }
        let mut got = [first, second];
        got.sort();
        assert_eq!(got, [*b"ab", *b"cd"]);
      }

      #[test]
      fn cancelling_one_of_two_pending_recvs_leaves_the_other() {
        let mut backend = new_backend();
        backend.init(64).unwrap();

        let (read_res, write_res) = socket_pair_handles();
        let mut cancelled = [0_u8; 4];
        let mut kept = [0_u8; 4];
        {
          let mut cancelled_bufs = [BufSliceMut::from_slice(&mut cancelled)];
          let mut kept_bufs = [BufSliceMut::from_slice(&mut kept)];
          backend.push(
            23,
            SysOp::Recv {
              fd: read_res.target(),
              bufs: &mut cancelled_bufs,
              from: None,
              flags: RecvFlags::empty(),
            },
          );
          backend.push(
            24,
            SysOp::Recv {
              fd: read_res.target(),
              bufs: &mut kept_bufs,
              from: None,
              flags: RecvFlags::empty(),
            },
          );
          assert_quiet(
            &mut backend,
            "two recvs without data must both stay pending",
          );

          backend.cancel(23);
          let done = collect(&mut backend, 1);
          assert_eq!(done.keys().collect::<Vec<_>>(), [&23]);
          assert!(done[&23] < 0);
          assert_quiet(&mut backend, "the other recv is still waiting");

          assert_eq!(send_payload(&write_res, b"kept"), 4);
          let done = collect(&mut backend, 1);
          assert_eq!(done.get(&24), Some(&4), "{done:?}");
        }
        assert_eq!(&kept, b"kept");
        assert_eq!(cancelled, [0; 4]);
      }

      #[test]
      fn a_send_completes_while_a_recv_waits_on_the_same_socket() {
        let mut backend = new_backend();
        backend.init(64).unwrap();

        let (ours, theirs) = socket_pair_handles();
        let mut incoming = [0_u8; 4];
        {
          let mut incoming_bufs = [BufSliceMut::from_slice(&mut incoming)];
          backend.push(
            25,
            SysOp::Recv {
              fd: ours.target(),
              bufs: &mut incoming_bufs,
              from: None,
              flags: RecvFlags::empty(),
            },
          );
          assert_quiet(&mut backend, "a recv without data must stay pending");

          let outgoing_bufs = [BufSlice::new(b"ping")];
          backend.push(
            26,
            SysOp::Send {
              fd: ours.target(),
              bufs: &outgoing_bufs,
              to: None,
              flags: SendFlags::empty(),
            },
          );
          let done = collect(&mut backend, 1);
          assert_eq!(done.get(&26), Some(&4), "{done:?}");
          assert_quiet(&mut backend, "the recv still has no data");

          let mut seen = [0_u8; 4];
          assert_eq!(recv_payload(&theirs, &mut seen), 4);
          assert_eq!(&seen, b"ping");

          assert_eq!(send_payload(&theirs, b"pong"), 4);
          let done = collect(&mut backend, 1);
          assert_eq!(done.get(&25), Some(&4), "{done:?}");
        }
        assert_eq!(&incoming, b"pong");
      }

      #[test]
      fn two_writes_to_one_pipe_both_complete() {
        use std::io::Read;

        let mut backend = new_backend();
        backend.init(64).unwrap();

        let (mut reader, writer) = std::io::pipe().expect("pipe() failed");
        #[cfg(unix)]
        let writer = own_raw(writer.into_raw_fd() as isize);
        #[cfg(windows)]
        let writer = own_raw(writer.into_raw_handle() as isize);

        let first = *b"one\n";
        let second = *b"two\n";
        let first_buf = [BufSlice::new(&first)];
        let second_buf = [BufSlice::new(&second)];
        backend.push(
          27,
          SysOp::Write {
            fd: writer.target(),
            bufs: &first_buf,
            offset: None,
            flags: WriteFlags::empty(),
          },
        );
        backend.push(
          28,
          SysOp::Write {
            fd: writer.target(),
            bufs: &second_buf,
            offset: None,
            flags: WriteFlags::empty(),
          },
        );

        let done = collect(&mut backend, 2);
        assert_eq!(done.get(&27), Some(&4), "{done:?}");
        assert_eq!(done.get(&28), Some(&4), "{done:?}");

        let mut seen = [0_u8; 8];
        reader.read_exact(&mut seen).unwrap();
        let valid_order = &seen == b"one\ntwo\n" || &seen == b"two\none\n";
        assert!(valid_order, "each write arrives whole: {seen:?}");
      }

      #[test]
      fn a_write_to_the_null_device_reports_its_byte_count() {
        let mut backend = new_backend();
        backend.init(64).unwrap();

        let path = if cfg!(windows) { "NUL" } else { "/dev/null" };
        let null = fs::OpenOptions::new()
          .write(true)
          .open(path)
          .expect("the null device opens for writing");
        #[cfg(unix)]
        let null = own_raw(null.into_raw_fd() as isize);
        #[cfg(windows)]
        let null = own_raw(null.into_raw_handle() as isize);

        let payload = *b"gone";
        let raw_buf = [BufSlice::new(&payload)];
        backend.push(
          29,
          SysOp::Write {
            fd: null.target(),
            bufs: &raw_buf,
            offset: None,
            flags: WriteFlags::empty(),
          },
        );

        let completed = wait_for_single_completion(&mut backend);
        assert_exact_result(&completed, 29, 4);
      }

      #[test]
      fn sock_name_reports_local_and_peer_addresses_and_rejects_bad_fd() {
        let mut backend = new_backend();
        backend.init(64).unwrap();

        let std_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let expected_local = std_listener.local_addr().unwrap();
        let client = std::net::TcpStream::connect(expected_local).unwrap();
        let expected_client = client.local_addr().unwrap();
        let (accepted, _) = std_listener.accept().unwrap();

        #[cfg(unix)]
        let server_h = Handle::from_std_tcp_stream(accepted);
        #[cfg(windows)]
        let server_h = Handle::from_std_tcp_stream(accepted);

        let mut local_out: Option<NetAddr> = None;
        backend.push(
          31,
          SysOp::SockName {
            fd: server_h.target(),
            peer: false,
            out: (&mut local_out).into(),
          },
        );
        let completed = wait_for_single_completion(&mut backend);
        assert_exact_result(&completed, 31, 0);
        assert_eq!(local_out, Some(NetAddr::from(expected_local)));

        let mut peer_out: Option<NetAddr> = None;
        backend.push(
          32,
          SysOp::SockName {
            fd: server_h.target(),
            peer: true,
            out: (&mut peer_out).into(),
          },
        );
        let completed = wait_for_single_completion(&mut backend);
        assert_exact_result(&completed, 32, 0);
        assert_eq!(peer_out, Some(NetAddr::from(expected_client)));

        let invalid = invalid_fd_handle();
        let mut bad_out: Option<NetAddr> = None;
        backend.push(
          33,
          SysOp::SockName {
            fd: invalid.target(),
            peer: false,
            out: (&mut bad_out).into(),
          },
        );
        let completed = wait_for_single_completion(&mut backend);
        assert_exact_result(&completed, 33, expect::BADF_SOCKET);
        assert!(bad_out.is_none());
        drop(client);
      }
    }
  };
}
