//! lio next to other async runtimes, on the same loopback workloads.
//!
//! Each group is one workload. Inside it, `lio-<backend>/qd_N` runs it on
//! every real lio backend this host has, and `<rival>/qd_N` on each other
//! runtime (see [`rivals`]), every one on a single-threaded executor of its
//! own, the shape that matches a single lio driver:
//!
//! - `tokio`: a current-thread runtime. Borrows buffers.
//! - `compio`: its own completion driver (io_uring, IOCP, or polling).
//!   Takes buffers by value and hands them back, as lio does.
//! - `monoio`: io_uring where the kernel has it, else its legacy (mio)
//!   driver. Takes buffers by value.
//! - `glommio`: io_uring only, so Linux only. Borrows buffers.
//!
//! One iteration is `qd` transfers in flight at once, run until all of
//! them have completed. Throughput is transfers per second.
//!
//! - `vs_runtimes/udp_64` — one 64-byte datagram over a connected UDP pair:
//!   a recv and a send. lio posts both with `when_done` callbacks and calls
//!   `run` until they finish. Each rival awaits `recv` and `send` together.
//! - `vs_runtimes/tcp_64` — the same 64 bytes over a connected TCP pair.
//! - `vs_runtimes/read_4k` — one 4 KiB `read_at` from offset 0 of a cached
//!   file. tokio has no asynchronous file I/O, so its side is what
//!   `tokio::fs` does underneath: a `pread` on the blocking pool through
//!   `spawn_blocking`. Every other rival uses its own file type, through
//!   whatever its driver does for a file on this host.
//!
//! Sockets, files, buffers and runtimes are made before timing, every
//! side's sockets in turn (see [`socket_pairs`]). Every side checks every
//! result. The rivals box one future per transfer, as lio boxes one
//! callback per operation.
//!
//! ```text
//! cargo bench -p lio --bench vs_runtimes
//! cargo bench -p lio --bench vs_runtimes -- udp_64
//! cargo bench -p lio --bench vs_runtimes -- monoio
//! ```
//!
//! On a busy machine, separate runs drift more than the difference being
//! measured. `VS_INTERLEAVE=<rounds>` instead alternates lio (its default
//! backend) and every rival round by round in one process and prints the
//! median ratio of lio to each within a round; see [`interleaved`].

use std::cell::{Cell, RefCell};
use std::fs::File;
use std::future::{Future, poll_fn};
use std::io::Write as _;
use std::net::{TcpListener, TcpStream, UdpSocket};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::rc::Rc;
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;

use compio::BufResult;
use compio::io::{AsyncRead as _, AsyncReadAt as _, AsyncWrite as _};
use criterion::{
  BenchmarkGroup, BenchmarkId, Criterion, Throughput, measurement::WallTime,
};
use lio::api::resource::Resource;
use lio::{Lio, api};
use monoio::io::{AsyncReadRent as _, AsyncWriteRent as _};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const PAYLOAD: usize = 64;
const PAYLOAD_BYTE: u8 = 7;
const FILE_LEN: usize = 4096;
const QUEUE_DEPTHS: [usize; 3] = [1, 32, 256];

// ---------------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------------

fn udp_pair() -> (UdpSocket, UdpSocket) {
  let a = UdpSocket::bind("127.0.0.1:0").unwrap();
  let b = UdpSocket::bind("127.0.0.1:0").unwrap();
  a.connect(b.local_addr().unwrap()).unwrap();
  b.connect(a.local_addr().unwrap()).unwrap();
  a.set_nonblocking(true).unwrap();
  b.set_nonblocking(true).unwrap();
  (a, b)
}

fn tcp_pair() -> (TcpStream, TcpStream) {
  let listener = TcpListener::bind("127.0.0.1:0").unwrap();
  let a = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
  let (b, _) = listener.accept().unwrap();
  for s in [&a, &b] {
    s.set_nodelay(true).unwrap();
    s.set_nonblocking(true).unwrap();
  }
  (a, b)
}

/// The file `read_4k` reads, in Cargo's scratch directory for benchmarks.
///
/// Not in `temp_dir()`: that is often tmpfs on Linux, which refuses reads
/// that must not wait (`RWF_NOWAIT`), so io_uring hands every one to a
/// kernel worker and the benchmark times that instead of a cached read.
struct TempFile(PathBuf);

impl TempFile {
  fn new() -> Self {
    let path = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
      .join(format!("lio-vs-runtimes-{}.bin", std::process::id()));
    let mut file = File::create(&path).unwrap();
    file.write_all(&[PAYLOAD_BYTE; FILE_LEN]).unwrap();
    file.sync_all().unwrap();
    Self(path)
  }
  fn open(&self) -> File {
    File::open(&self.0).unwrap()
  }
  fn path(&self) -> &Path {
    &self.0
  }
}

impl Drop for TempFile {
  fn drop(&mut self) {
    let _ = std::fs::remove_file(&self.0);
  }
}

// ---------------------------------------------------------------------------
// lio side
// ---------------------------------------------------------------------------

type Slot = Rc<RefCell<Option<Vec<u8>>>>;

fn slot(buf: Vec<u8>) -> Slot {
  Rc::new(RefCell::new(Some(buf)))
}

struct LioPair {
  sender: Resource,
  receiver: Resource,
  send_buf: Slot,
  recv_buf: Slot,
}

/// `qd` send+recv transfers, posted together, run to completion.
struct LioSockets {
  lio: Lio,
  pairs: Vec<LioPair>,
  done: Rc<Cell<usize>>,
}

impl LioSockets {
  fn new(lio: Lio, pairs: Vec<(Resource, Resource)>) -> Self {
    let pairs = pairs
      .into_iter()
      .map(|(sender, receiver)| LioPair {
        sender,
        receiver,
        send_buf: slot(vec![PAYLOAD_BYTE; PAYLOAD]),
        recv_buf: slot(vec![0; PAYLOAD]),
      })
      .collect();
    Self { lio, pairs, done: Rc::new(Cell::new(0)) }
  }

  fn batch(&self) {
    self.done.set(0);
    for pair in &self.pairs {
      let done = Rc::clone(&self.done);
      let slot = Rc::clone(&pair.recv_buf);
      let buf = slot.borrow_mut().take().unwrap();
      api::recv(&pair.receiver, buf, None).with_lio(&self.lio).when_done(
        move |(result, buf)| {
          assert_eq!(result.unwrap(), PAYLOAD);
          assert_eq!(buf[0], PAYLOAD_BYTE);
          assert_eq!(buf[PAYLOAD - 1], PAYLOAD_BYTE);
          *slot.borrow_mut() = Some(buf);
          done.set(done.get() + 1);
        },
      );

      let done = Rc::clone(&self.done);
      let slot = Rc::clone(&pair.send_buf);
      let buf = slot.borrow_mut().take().unwrap();
      api::send(&pair.sender, buf, None).with_lio(&self.lio).when_done(
        move |(result, buf)| {
          assert_eq!(result.unwrap(), PAYLOAD);
          *slot.borrow_mut() = Some(buf);
          done.set(done.get() + 1);
        },
      );
    }
    let pending = self.pairs.len() * 2;
    while self.done.get() < pending {
      self.lio.run().unwrap();
    }
  }
}

/// `qd` 4 KiB `read_at`s of one file, posted together, run to completion.
struct LioReads {
  lio: Lio,
  file: Resource,
  buffers: Rc<RefCell<Vec<Vec<u8>>>>,
  done: Rc<Cell<usize>>,
  depth: usize,
}

impl LioReads {
  fn new(lio: Lio, file: File, depth: usize) -> Self {
    Self {
      lio,
      file: file_resource(file),
      buffers: Rc::new(RefCell::new(
        (0..depth).map(|_| vec![0; FILE_LEN]).collect(),
      )),
      done: Rc::new(Cell::new(0)),
      depth,
    }
  }

  fn batch(&self) {
    self.done.set(0);
    for _ in 0..self.depth {
      let done = Rc::clone(&self.done);
      let buffers = Rc::clone(&self.buffers);
      let buf = self.buffers.borrow_mut().pop().unwrap();
      api::read_at(&self.file, buf, 0).with_lio(&self.lio).when_done(
        move |(result, buf)| {
          assert_eq!(result.unwrap(), FILE_LEN);
          assert_eq!(buf[0], PAYLOAD_BYTE);
          assert_eq!(buf[FILE_LEN - 1], PAYLOAD_BYTE);
          buffers.borrow_mut().push(buf);
          done.set(done.get() + 1);
        },
      );
    }
    while self.done.get() < self.depth {
      self.lio.run().unwrap();
    }
  }
}

/// A connected pair of std sockets, the sender first.
enum StdPair {
  Udp(UdpSocket, UdpSocket),
  Tcp(TcpStream, TcpStream),
}

/// `depth` pairs of `workload` for each of `sides` fixtures, made in turn:
/// pair `i` of every side before pair `i + 1` of any, with the side that
/// goes first rotating.
///
/// On macOS a loopback TCP connection opened earlier delivers more slowly
/// once a few hundred are open: with each side's pairs made in a block,
/// the side made first is the slow one, by up to four times at 256 pairs.
/// Made in turn, every side has connections of the same ages.
fn socket_pairs(
  workload: Workload,
  depth: usize,
  sides: usize,
) -> Vec<Vec<StdPair>> {
  let mut pairs: Vec<Vec<StdPair>> = (0..sides).map(|_| Vec::new()).collect();
  for i in 0..depth {
    // Each side goes first in turn, so none always has the newer pair.
    for side in (0..sides).map(|k| (i + k) % sides) {
      pairs[side].push(match workload {
        Workload::Udp => {
          let (a, b) = udp_pair();
          StdPair::Udp(a, b)
        }
        Workload::Tcp => {
          let (a, b) = tcp_pair();
          StdPair::Tcp(a, b)
        }
      });
    }
  }
  pairs
}

/// `pairs` on `lio`, warmed up.
fn lio_sockets(lio: Lio, pairs: Vec<StdPair>) -> LioSockets {
  let pairs = pairs
    .into_iter()
    .map(|pair| match pair {
      StdPair::Udp(a, b) => (udp_resource(a), udp_resource(b)),
      StdPair::Tcp(a, b) => (tcp_resource(a), tcp_resource(b)),
    })
    .collect();
  let sockets = LioSockets::new(lio, pairs);
  for _ in 0..8 {
    sockets.batch();
  }
  sockets
}

/// Makes a driver of a given capacity on one backend.
type MakeLio = Box<dyn Fn(usize) -> std::io::Result<Lio>>;

/// Every real backend this host has that starts, by name.
fn backends() -> Vec<(&'static str, MakeLio)> {
  let mut backends: Vec<(&'static str, MakeLio)> = Vec::new();
  #[cfg(all(feature = "backend_impls", target_os = "linux"))]
  backends.push((
    "io_uring",
    Box::new(|cap| {
      Lio::new_with_backend(lio::backend::impls::IoUring::new(), cap)
    }),
  ));
  #[cfg(all(
    feature = "backend_impls",
    any(
      target_os = "linux",
      target_os = "macos",
      target_os = "ios",
      target_os = "tvos",
      target_os = "watchos",
      target_os = "freebsd",
      target_os = "dragonfly",
      target_os = "openbsd",
      target_os = "netbsd"
    )
  ))]
  backends.push((
    "poller",
    Box::new(|cap| {
      Lio::new_with_backend(lio::backend::impls::Poller::new(), cap)
    }),
  ));
  #[cfg(all(feature = "backend_impls", windows))]
  backends.push((
    "iocp",
    Box::new(|cap| {
      Lio::new_with_backend(lio::backend::impls::Iocp::new(), cap)
    }),
  ));
  backends.retain(|(name, make)| match make(2) {
    Ok(_) => true,
    Err(err) => {
      eprintln!("vs_runtimes: skipping lio-{name}: {err}");
      false
    }
  });
  backends
}

/// Every lio backend and every rival on `workload`, at every depth.
///
/// Criterion calls a closure only for a selected benchmark, once per
/// sample. At a depth, the first call makes the fixtures of every side
/// together, from [`socket_pairs`].
fn bench_sockets(
  group: &mut BenchmarkGroup<'_, WallTime>,
  workload: Workload,
  backends: &[(&'static str, MakeLio)],
  rivals: &[Rival],
) {
  for depth in QUEUE_DEPTHS {
    group.throughput(Throughput::Elements(depth as u64));
    let fixtures: RefCell<Option<(Vec<LioSockets>, Vec<Batch>)>> =
      RefCell::new(None);
    let make = || {
      let mut pairs =
        socket_pairs(workload, depth, backends.len() + rivals.len());
      let rival_pairs = pairs.split_off(backends.len());
      let lio = backends
        .iter()
        .zip(pairs)
        .map(|((_, make), pairs)| lio_sockets(make(depth * 2).unwrap(), pairs))
        .collect();
      let rivals = rivals
        .iter()
        .zip(rival_pairs)
        .map(|(rival, pairs)| warmed((rival.sockets)(workload, pairs)))
        .collect();
      (lio, rivals)
    };
    let qd = format!("qd_{depth}");
    for (i, (name, _)) in backends.iter().enumerate() {
      group.bench_function(BenchmarkId::new(format!("lio-{name}"), &qd), |b| {
        let mut fixtures = fixtures.borrow_mut();
        let sockets = &fixtures.get_or_insert_with(make).0[i];
        b.iter(|| sockets.batch())
      });
    }
    for (i, rival) in rivals.iter().enumerate() {
      group.bench_function(BenchmarkId::new(rival.name, &qd), |b| {
        let mut fixtures = fixtures.borrow_mut();
        let batch = &mut fixtures.get_or_insert_with(make).1[i];
        b.iter(&mut **batch)
      });
    }
  }
}

/// Every lio backend and every rival reading a file, at every depth.
fn bench_read(
  group: &mut BenchmarkGroup<'_, WallTime>,
  backends: &[(&'static str, MakeLio)],
  rivals: &[Rival],
  file: &TempFile,
) {
  for depth in QUEUE_DEPTHS {
    group.throughput(Throughput::Elements(depth as u64));
    let qd = format!("qd_{depth}");
    for (name, make) in backends {
      let mut reads = None;
      group.bench_function(BenchmarkId::new(format!("lio-{name}"), &qd), |b| {
        let reads = reads.get_or_insert_with(|| {
          let reads = LioReads::new(make(depth).unwrap(), file.open(), depth);
          for _ in 0..8 {
            reads.batch();
          }
          reads
        });
        b.iter(|| reads.batch())
      });
    }
    for rival in rivals {
      let mut reads = None;
      group.bench_function(BenchmarkId::new(rival.name, &qd), |b| {
        let batch = reads
          .get_or_insert_with(|| warmed((rival.reads)(file.path(), depth)));
        b.iter(&mut **batch)
      });
    }
  }
}

// ---------------------------------------------------------------------------
// Rivals
// ---------------------------------------------------------------------------

/// What runs one batch of a rival's fixture.
type Batch = Box<dyn FnMut()>;

/// Another runtime, run on the same workloads as lio, each on a
/// single-threaded executor of its own.
struct Rival {
  name: &'static str,
  /// `pairs` of the workload on a fresh runtime.
  sockets: fn(Workload, Vec<StdPair>) -> Batch,
  /// `depth` 4 KiB `read_at`s of the file at a path on a fresh runtime.
  reads: fn(&Path, usize) -> Batch,
}

/// Every rival this host runs.
fn rivals() -> Vec<Rival> {
  let rivals = vec![
    Rival { name: "tokio", sockets: tokio_sockets, reads: tokio_reads },
    Rival { name: "compio", sockets: compio_sockets, reads: compio_reads },
    Rival { name: "monoio", sockets: monoio_sockets, reads: monoio_reads },
  ];
  #[cfg(target_os = "linux")]
  let rivals = {
    let mut rivals = rivals;
    match glommio::LocalExecutorBuilder::default().make() {
      Ok(_) => rivals.push(Rival {
        name: "glommio",
        sockets: glommio_side::sockets,
        reads: glommio_side::reads,
      }),
      Err(err) => eprintln!("vs_runtimes: skipping glommio: {err}"),
    }
    rivals
  };
  rivals
}

fn warmed(mut batch: Batch) -> Batch {
  for _ in 0..8 {
    batch();
  }
  batch
}

/// The sockets of UDP `pairs`, the sender first.
fn udp_pairs(
  pairs: Vec<StdPair>,
) -> impl Iterator<Item = (UdpSocket, UdpSocket)> {
  pairs.into_iter().map(|pair| {
    let StdPair::Udp(a, b) = pair else {
      unreachable!("a UDP workload is made of UDP pairs")
    };
    (a, b)
  })
}

/// The streams of TCP `pairs`, the sender first.
fn tcp_pairs(
  pairs: Vec<StdPair>,
) -> impl Iterator<Item = (TcpStream, TcpStream)> {
  pairs.into_iter().map(|pair| {
    let StdPair::Tcp(a, b) = pair else {
      unreachable!("a TCP workload is made of TCP pairs")
    };
    (a, b)
  })
}

/// Polls every future until all are done, as `futures::join_all` does.
async fn join_all<F: Future<Output = ()>>(futures: Vec<F>) {
  let mut futures: Vec<Option<Pin<Box<F>>>> =
    futures.into_iter().map(|f| Some(Box::pin(f))).collect();
  poll_fn(|cx| {
    let mut pending = false;
    for slot in &mut futures {
      if let Some(future) = slot {
        if future.as_mut().poll(cx).is_ready() {
          *slot = None;
        } else {
          pending = true;
        }
      }
    }
    if pending { Poll::Pending } else { Poll::Ready(()) }
  })
  .await
}

/// Polls both futures until both are done, as `tokio::join!` does.
async fn join2<A: Future, B: Future>(a: A, b: B) -> (A::Output, B::Output) {
  let (mut a, mut b) = (std::pin::pin!(a), std::pin::pin!(b));
  let (mut ra, mut rb) = (None, None);
  poll_fn(|cx| {
    if ra.is_none()
      && let Poll::Ready(v) = a.as_mut().poll(cx)
    {
      ra = Some(v);
    }
    if rb.is_none()
      && let Poll::Ready(v) = b.as_mut().poll(cx)
    {
      rb = Some(v);
    }
    if ra.is_some() && rb.is_some() { Poll::Ready(()) } else { Poll::Pending }
  })
  .await;
  (ra.unwrap(), rb.unwrap())
}

/// A socket pair for a runtime that borrows buffers (tokio, glommio).
struct Pair<S> {
  sender: S,
  receiver: S,
  send_buf: Vec<u8>,
  recv_buf: Vec<u8>,
}

impl<S> Pair<S> {
  fn new(sender: S, receiver: S) -> Self {
    Self {
      sender,
      receiver,
      send_buf: vec![PAYLOAD_BYTE; PAYLOAD],
      recv_buf: vec![0; PAYLOAD],
    }
  }
}

/// A socket pair for a runtime that takes buffers by value and hands them
/// back with the result (compio, monoio), so each buffer is out while its
/// operation runs.
struct OwnedPair<S> {
  sender: S,
  receiver: S,
  send_buf: Option<Vec<u8>>,
  recv_buf: Option<Vec<u8>>,
}

impl<S> OwnedPair<S> {
  fn new(sender: S, receiver: S) -> Self {
    Self {
      sender,
      receiver,
      send_buf: Some(vec![PAYLOAD_BYTE; PAYLOAD]),
      recv_buf: Some(vec![0; PAYLOAD]),
    }
  }
}

fn check_recv(n: std::io::Result<usize>, buf: &[u8]) {
  assert_eq!(n.unwrap(), PAYLOAD);
  assert_eq!(buf[0], PAYLOAD_BYTE);
  assert_eq!(buf[PAYLOAD - 1], PAYLOAD_BYTE);
}

fn check_read(n: std::io::Result<usize>, buf: &[u8]) {
  assert_eq!(n.unwrap(), FILE_LEN);
  assert_eq!(buf[0], PAYLOAD_BYTE);
  assert_eq!(buf[FILE_LEN - 1], PAYLOAD_BYTE);
}

/// `depth` buffers for file reads.
fn read_buffers(depth: usize) -> Vec<Vec<u8>> {
  (0..depth).map(|_| vec![0; FILE_LEN]).collect()
}

// ---------------------------------------------------------------------------
// tokio: current-thread runtime, borrowed buffers
// ---------------------------------------------------------------------------

async fn tokio_udp(pairs: &mut [Pair<tokio::net::UdpSocket>]) {
  join_all(
    pairs
      .iter_mut()
      .map(|p| async move {
        let (r, s) = tokio::join!(
          p.receiver.recv(&mut p.recv_buf),
          p.sender.send(&p.send_buf)
        );
        check_recv(r, &p.recv_buf);
        assert_eq!(s.unwrap(), PAYLOAD);
      })
      .collect(),
  )
  .await
}

async fn tokio_tcp(pairs: &mut [Pair<tokio::net::TcpStream>]) {
  join_all(
    pairs
      .iter_mut()
      .map(|p| async move {
        let Pair { sender, receiver, send_buf, recv_buf } = p;
        let (r, s) =
          tokio::join!(receiver.read(recv_buf), sender.write(send_buf));
        check_recv(r, recv_buf);
        assert_eq!(s.unwrap(), PAYLOAD);
      })
      .collect(),
  )
  .await
}

/// What `tokio::fs` does underneath: a `pread` on the blocking pool.
async fn tokio_read(file: &Arc<File>, buffers: &mut Vec<Vec<u8>>) {
  let handles: Vec<_> = buffers
    .drain(..)
    .map(|mut buf| {
      let file = Arc::clone(file);
      tokio::task::spawn_blocking(move || {
        let n = read_at(&file, &mut buf);
        (n, buf)
      })
    })
    .collect();
  for handle in handles {
    let (n, buf) = handle.await.unwrap();
    check_read(n, &buf);
    buffers.push(buf);
  }
}

fn tokio_runtime() -> tokio::runtime::Runtime {
  tokio::runtime::Builder::new_current_thread().enable_io().build().unwrap()
}

fn tokio_sockets(workload: Workload, pairs: Vec<StdPair>) -> Batch {
  let rt = tokio_runtime();
  match workload {
    Workload::Udp => {
      let mut pairs: Vec<_> = rt.block_on(async {
        udp_pairs(pairs)
          .map(|(a, b)| {
            Pair::new(
              tokio::net::UdpSocket::from_std(a).unwrap(),
              tokio::net::UdpSocket::from_std(b).unwrap(),
            )
          })
          .collect()
      });
      Box::new(move || rt.block_on(tokio_udp(&mut pairs)))
    }
    Workload::Tcp => {
      let mut pairs: Vec<_> = rt.block_on(async {
        tcp_pairs(pairs)
          .map(|(a, b)| {
            Pair::new(
              tokio::net::TcpStream::from_std(a).unwrap(),
              tokio::net::TcpStream::from_std(b).unwrap(),
            )
          })
          .collect()
      });
      Box::new(move || rt.block_on(tokio_tcp(&mut pairs)))
    }
  }
}

fn tokio_reads(path: &Path, depth: usize) -> Batch {
  let rt = tokio_runtime();
  let file = Arc::new(File::open(path).unwrap());
  let mut buffers = read_buffers(depth);
  Box::new(move || rt.block_on(tokio_read(&file, &mut buffers)))
}

// ---------------------------------------------------------------------------
// compio: its own driver, owned buffers
// ---------------------------------------------------------------------------

async fn compio_udp(pairs: &mut [OwnedPair<compio::net::UdpSocket>]) {
  join_all(
    pairs
      .iter_mut()
      .map(|p| async move {
        let OwnedPair { sender, receiver, send_buf, recv_buf } = p;
        let (BufResult(r, rb), BufResult(s, sb)) = join2(
          receiver.recv(recv_buf.take().unwrap()),
          sender.send(send_buf.take().unwrap()),
        )
        .await;
        check_recv(r, &rb);
        assert_eq!(s.unwrap(), PAYLOAD);
        *recv_buf = Some(rb);
        *send_buf = Some(sb);
      })
      .collect(),
  )
  .await
}

async fn compio_tcp(pairs: &mut [OwnedPair<compio::net::TcpStream>]) {
  join_all(
    pairs
      .iter_mut()
      .map(|p| async move {
        let OwnedPair { sender, receiver, send_buf, recv_buf } = p;
        let (BufResult(r, rb), BufResult(s, sb)) = join2(
          receiver.read(recv_buf.take().unwrap()),
          sender.write(send_buf.take().unwrap()),
        )
        .await;
        check_recv(r, &rb);
        assert_eq!(s.unwrap(), PAYLOAD);
        *recv_buf = Some(rb);
        *send_buf = Some(sb);
      })
      .collect(),
  )
  .await
}

fn compio_sockets(workload: Workload, pairs: Vec<StdPair>) -> Batch {
  let rt = compio::runtime::Runtime::new().unwrap();
  match workload {
    Workload::Udp => {
      let mut pairs: Vec<_> = rt.enter(|| {
        udp_pairs(pairs)
          .map(|(a, b)| {
            OwnedPair::new(
              compio::net::UdpSocket::from_std(a).unwrap(),
              compio::net::UdpSocket::from_std(b).unwrap(),
            )
          })
          .collect()
      });
      Box::new(move || rt.block_on(compio_udp(&mut pairs)))
    }
    Workload::Tcp => {
      let mut pairs: Vec<_> = rt.enter(|| {
        tcp_pairs(pairs)
          .map(|(a, b)| {
            OwnedPair::new(
              compio::net::TcpStream::from_std(a).unwrap(),
              compio::net::TcpStream::from_std(b).unwrap(),
            )
          })
          .collect()
      });
      Box::new(move || rt.block_on(compio_tcp(&mut pairs)))
    }
  }
}

/// compio's own `File::read_at`, through whatever its driver does for a
/// file on this host.
fn compio_reads(path: &Path, depth: usize) -> Batch {
  let rt = compio::runtime::Runtime::new().unwrap();
  let file = rt.block_on(compio::fs::File::open(path)).unwrap();
  let mut buffers = read_buffers(depth);
  Box::new(move || {
    rt.block_on(async {
      let (file, done) = (&file, &RefCell::new(Vec::with_capacity(depth)));
      join_all(
        std::mem::take(&mut buffers)
          .into_iter()
          .map(|buf| async move {
            let BufResult(n, buf) = file.read_at(buf, 0).await;
            check_read(n, &buf);
            done.borrow_mut().push(buf);
          })
          .collect(),
      )
      .await;
      buffers = done.take();
    })
  })
}

// ---------------------------------------------------------------------------
// monoio: io_uring where it starts, else its legacy (mio) driver; owned
// buffers
// ---------------------------------------------------------------------------

async fn monoio_udp(pairs: &mut [OwnedPair<monoio::net::udp::UdpSocket>]) {
  join_all(
    pairs
      .iter_mut()
      .map(|p| async move {
        let OwnedPair { sender, receiver, send_buf, recv_buf } = p;
        let ((r, rb), (s, sb)) = join2(
          receiver.recv(recv_buf.take().unwrap()),
          sender.send(send_buf.take().unwrap()),
        )
        .await;
        check_recv(r, &rb);
        assert_eq!(s.unwrap(), PAYLOAD);
        *recv_buf = Some(rb);
        *send_buf = Some(sb);
      })
      .collect(),
  )
  .await
}

async fn monoio_tcp(pairs: &mut [OwnedPair<monoio::net::TcpStream>]) {
  join_all(
    pairs
      .iter_mut()
      .map(|p| async move {
        let OwnedPair { sender, receiver, send_buf, recv_buf } = p;
        let ((r, rb), (s, sb)) = join2(
          receiver.read(recv_buf.take().unwrap()),
          sender.write(send_buf.take().unwrap()),
        )
        .await;
        check_recv(r, &rb);
        assert_eq!(s.unwrap(), PAYLOAD);
        *recv_buf = Some(rb);
        *send_buf = Some(sb);
      })
      .collect(),
  )
  .await
}

/// A monoio runtime: io_uring where the kernel has it, else the legacy
/// driver.
macro_rules! monoio_runtime {
  () => {
    monoio::RuntimeBuilder::<monoio::FusionDriver>::new().build().unwrap()
  };
}

fn monoio_sockets(workload: Workload, pairs: Vec<StdPair>) -> Batch {
  let mut rt = monoio_runtime!();
  match workload {
    Workload::Udp => {
      let mut pairs: Vec<_> = rt.block_on(async {
        udp_pairs(pairs)
          .map(|(a, b)| {
            OwnedPair::new(
              monoio::net::udp::UdpSocket::from_std(a).unwrap(),
              monoio::net::udp::UdpSocket::from_std(b).unwrap(),
            )
          })
          .collect()
      });
      Box::new(move || rt.block_on(monoio_udp(&mut pairs)))
    }
    Workload::Tcp => {
      let mut pairs: Vec<_> = rt.block_on(async {
        tcp_pairs(pairs)
          .map(|(a, b)| {
            OwnedPair::new(
              monoio::net::TcpStream::from_std(a).unwrap(),
              monoio::net::TcpStream::from_std(b).unwrap(),
            )
          })
          .collect()
      });
      Box::new(move || rt.block_on(monoio_tcp(&mut pairs)))
    }
  }
}

/// monoio's own `File::read_at`: on io_uring a read, on the legacy driver
/// a `pread` made inline.
fn monoio_reads(path: &Path, depth: usize) -> Batch {
  let mut rt = monoio_runtime!();
  let std_file = File::open(path).unwrap();
  let file =
    rt.block_on(async { monoio::fs::File::from_std(std_file) }).unwrap();
  let mut buffers = read_buffers(depth);
  Box::new(move || {
    rt.block_on(async {
      let (file, done) = (&file, &RefCell::new(Vec::with_capacity(depth)));
      join_all(
        std::mem::take(&mut buffers)
          .into_iter()
          .map(|buf| async move {
            let (n, buf) = file.read_at(buf, 0).await;
            check_read(n, &buf);
            done.borrow_mut().push(buf);
          })
          .collect(),
      )
      .await;
      buffers = done.take();
    })
  })
}

// ---------------------------------------------------------------------------
// glommio: io_uring only, so Linux only; borrowed buffers
// ---------------------------------------------------------------------------

#[cfg(target_os = "linux")]
mod glommio_side {
  use futures_lite::{AsyncReadExt as _, AsyncWriteExt as _};
  use glommio::LocalExecutor;
  use glommio::io::BufferedFile;
  use glommio::net::{TcpStream, UdpSocket};

  use super::*;

  fn executor() -> LocalExecutor {
    glommio::LocalExecutorBuilder::default().make().unwrap()
  }

  /// A std socket handed to glommio.
  fn adopt<T: std::os::fd::FromRawFd>(
    socket: impl std::os::fd::IntoRawFd,
  ) -> T {
    // SAFETY: `into_raw_fd` gives up an open descriptor that nothing else
    // owns, and glommio takes ownership of it.
    unsafe { T::from_raw_fd(socket.into_raw_fd()) }
  }

  async fn udp(pairs: &mut [Pair<UdpSocket>]) {
    join_all(
      pairs
        .iter_mut()
        .map(|p| async move {
          let Pair { sender, receiver, send_buf, recv_buf } = p;
          let (r, s) =
            join2(receiver.recv(recv_buf), sender.send(send_buf)).await;
          check_recv(r.map_err(std::io::Error::from), recv_buf);
          assert_eq!(s.unwrap(), PAYLOAD);
        })
        .collect(),
    )
    .await
  }

  async fn tcp(pairs: &mut [Pair<TcpStream>]) {
    join_all(
      pairs
        .iter_mut()
        .map(|p| async move {
          let Pair { sender, receiver, send_buf, recv_buf } = p;
          let (r, s) =
            join2(receiver.read(recv_buf), sender.write(send_buf)).await;
          check_recv(r, recv_buf);
          assert_eq!(s.unwrap(), PAYLOAD);
        })
        .collect(),
    )
    .await
  }

  /// Sockets and the executor they are on, dropped in that order.
  struct Fixture<P> {
    pairs: Vec<P>,
    ex: LocalExecutor,
  }

  pub(super) fn sockets(workload: Workload, pairs: Vec<StdPair>) -> Batch {
    let ex = executor();
    match workload {
      Workload::Udp => {
        let pairs: Vec<Pair<UdpSocket>> = ex.run(async {
          udp_pairs(pairs).map(|(a, b)| Pair::new(adopt(a), adopt(b))).collect()
        });
        let mut f = Fixture { pairs, ex };
        Box::new(move || {
          // The whole fixture, not each field, so its drop order holds.
          let f = &mut f;
          f.ex.run(udp(&mut f.pairs))
        })
      }
      Workload::Tcp => {
        let pairs: Vec<Pair<TcpStream>> = ex.run(async {
          tcp_pairs(pairs).map(|(a, b)| Pair::new(adopt(a), adopt(b))).collect()
        });
        let mut f = Fixture { pairs, ex };
        Box::new(move || {
          // The whole fixture, not each field, so its drop order holds.
          let f = &mut f;
          f.ex.run(tcp(&mut f.pairs))
        })
      }
    }
  }

  /// glommio's `BufferedFile::read_at`, through the page cache. It
  /// allocates the buffer it returns, so there are none to hand back.
  pub(super) fn reads(path: &Path, depth: usize) -> Batch {
    let ex = executor();
    let file = ex.run(BufferedFile::open(path)).unwrap();
    Box::new(move || {
      ex.run(async {
        let file = &file;
        join_all(
          (0..depth)
            .map(|_| async move {
              let buf = file.read_at(0, FILE_LEN).await.unwrap();
              check_read(Ok(buf.len()), &buf);
            })
            .collect(),
        )
        .await
      })
    })
  }
}

// ---------------------------------------------------------------------------

/// A socket workload: what a pair of sockets carries.
#[derive(Clone, Copy)]
enum Workload {
  Udp,
  Tcp,
}

/// Runs lio and every rival in alternating rounds, in one process, and
/// prints the median of the per-round ratios of lio to each.
///
/// Separate Criterion runs drift on a busy machine: the scheduler moves the
/// process between core types, and loopback delivery runs on a kernel
/// thread of its own. A drift lasting longer than a round shifts every side
/// alike, so the ratio within a round is what is compared.
///
/// ```text
/// VS_INTERLEAVE=40 cargo bench -p lio --bench vs_runtimes
/// VS_INTERLEAVE=40 VS_FILTER=tcp_64/qd_256 cargo bench -p lio --bench vs_runtimes
/// ```
fn interleaved(rounds: usize, rivals: &[Rival]) {
  const ROUND: Duration = Duration::from_millis(25);
  let filter = std::env::var("VS_FILTER").unwrap_or_default();
  let median = |values: &mut Vec<f64>| {
    values.sort_by(f64::total_cmp);
    values[values.len() / 2]
  };
  print!("{:8} {:>7} {:>10}", "workload", "depth", "lio us");
  for rival in rivals {
    print!(" {:>10}", format!("{} us", rival.name));
  }
  for rival in rivals {
    print!(" {:>12}", format!("lio/{}", rival.name));
  }
  println!();
  for (workload, name) in [(Workload::Udp, "udp_64"), (Workload::Tcp, "tcp_64")]
  {
    for depth in QUEUE_DEPTHS {
      if !filter.is_empty() && !format!("{name}/qd_{depth}").contains(&filter) {
        continue;
      }
      let mut pairs = socket_pairs(workload, depth, 1 + rivals.len());
      let rival_pairs = pairs.split_off(1);
      let lio = lio_sockets(Lio::new(depth * 2).unwrap(), pairs.pop().unwrap());
      let mut sides: Vec<Batch> = vec![Box::new(move || lio.batch())];
      sides.extend(
        rivals
          .iter()
          .zip(rival_pairs)
          .map(|(rival, pairs)| warmed((rival.sockets)(workload, pairs))),
      );
      // Enough batches for a round of about ROUND on the slowest side.
      let started = std::time::Instant::now();
      for side in &mut sides {
        side();
      }
      let batches = (ROUND.as_secs_f64() / started.elapsed().as_secs_f64())
        .ceil()
        .max(1.0) as usize;
      let n = sides.len();
      let mut micros = vec![Vec::new(); n];
      let mut ratios = vec![Vec::new(); n];
      for round in 0..rounds {
        // Each side goes first in turn.
        let mut us = vec![0.0; n];
        for k in 0..n {
          let side = (round + k) % n;
          let started = std::time::Instant::now();
          for _ in 0..batches {
            sides[side]();
          }
          us[side] = started.elapsed().as_secs_f64() * 1e6 / batches as f64;
        }
        for side in 0..n {
          micros[side].push(us[side]);
          ratios[side].push(us[0] / us[side]);
        }
      }
      print!("{name:8} {:>7}", format!("qd_{depth}"));
      for values in &mut micros {
        print!(" {:>10.2}", median(values));
      }
      for values in &mut ratios[1..] {
        print!(" {:>12.3}", median(values));
      }
      println!();
    }
  }
}

/// Runs one side of one socket workload for a fixed number of batches and
/// exits, for a profiler or `strace` to watch.
///
/// `VS_PROFILE=<workload>/qd_<depth>/<side>`, where `<side>` is a rival's
/// name or `lio-<backend>`. `VS_BATCHES` sets the batch count (default
/// 100000).
///
/// ```text
/// VS_PROFILE=tcp_64/qd_32/lio-io_uring cargo bench -p lio --bench vs_runtimes
/// ```
fn profile(spec: &str, rivals: &[Rival]) {
  let parts: Vec<&str> = spec.split('/').collect();
  let [workload, depth, side] = parts[..] else {
    panic!("VS_PROFILE is <workload>/qd_<depth>/<side>, not {spec:?}")
  };
  let workload = match workload {
    "udp_64" => Workload::Udp,
    "tcp_64" => Workload::Tcp,
    _ => panic!("VS_PROFILE: no workload {workload:?}"),
  };
  let depth: usize = depth
    .strip_prefix("qd_")
    .and_then(|d| d.parse().ok())
    .unwrap_or_else(|| panic!("VS_PROFILE: no depth {depth:?}"));
  let batches: usize =
    std::env::var("VS_BATCHES").map_or(100_000, |b| b.parse().unwrap());
  let pairs = socket_pairs(workload, depth, 1).pop().unwrap();
  let mut batch: Batch = if let Some(backend) = side.strip_prefix("lio-") {
    let (_, make) = backends()
      .into_iter()
      .find(|(name, _)| *name == backend)
      .unwrap_or_else(|| panic!("VS_PROFILE: no lio backend {backend:?}"));
    let sockets = lio_sockets(make(depth * 2).unwrap(), pairs);
    Box::new(move || sockets.batch())
  } else {
    let rival = rivals
      .iter()
      .find(|r| r.name == side)
      .unwrap_or_else(|| panic!("VS_PROFILE: no rival {side:?}"));
    warmed((rival.sockets)(workload, pairs))
  };
  let started = std::time::Instant::now();
  for _ in 0..batches {
    batch();
  }
  let us = started.elapsed().as_secs_f64() * 1e6 / batches as f64;
  println!("{spec}: {batches} batches, {us:.2} us each");
}

fn main() {
  let rivals = rivals();
  if let Ok(spec) = std::env::var("VS_PROFILE") {
    profile(&spec, &rivals);
    return;
  }
  if let Ok(rounds) = std::env::var("VS_INTERLEAVE") {
    interleaved(rounds.parse().unwrap(), &rivals);
    return;
  }
  let mut criterion = Criterion::default()
    .sample_size(50)
    .warm_up_time(Duration::from_secs(1))
    .measurement_time(Duration::from_secs(3))
    .configure_from_args();

  let file = TempFile::new();
  let backends = backends();
  for (workload, name) in [
    (Workload::Udp, format!("udp_{PAYLOAD}")),
    (Workload::Tcp, format!("tcp_{PAYLOAD}")),
  ] {
    let mut group = criterion.benchmark_group(format!("vs_runtimes/{name}"));
    bench_sockets(&mut group, workload, &backends, &rivals);
    group.finish();
  }
  let mut group = criterion.benchmark_group("vs_runtimes/read_4k");
  bench_read(&mut group, &backends, &rivals, &file);
  group.finish();
  criterion.final_summary();
}

// ---------------------------------------------------------------------------
// Platform glue: hand a std handle to a Resource, and a positioned read.
// ---------------------------------------------------------------------------

#[cfg(unix)]
fn owned_fd<T: Into<std::os::fd::OwnedFd>>(handle: T) -> Resource {
  Resource::from(handle.into())
}

#[cfg(unix)]
fn udp_resource(socket: UdpSocket) -> Resource {
  owned_fd(socket)
}
#[cfg(unix)]
fn tcp_resource(stream: TcpStream) -> Resource {
  owned_fd(stream)
}
#[cfg(unix)]
fn file_resource(file: File) -> Resource {
  owned_fd(file)
}
#[cfg(unix)]
fn read_at(file: &File, buf: &mut [u8]) -> std::io::Result<usize> {
  std::os::unix::fs::FileExt::read_at(file, buf, 0)
}

#[cfg(windows)]
fn udp_resource(socket: UdpSocket) -> Resource {
  Resource::from(std::os::windows::io::OwnedSocket::from(socket))
}
#[cfg(windows)]
fn tcp_resource(stream: TcpStream) -> Resource {
  Resource::from(std::os::windows::io::OwnedSocket::from(stream))
}
#[cfg(windows)]
fn file_resource(file: File) -> Resource {
  Resource::from(std::os::windows::io::OwnedHandle::from(file))
}
#[cfg(windows)]
fn read_at(file: &File, buf: &mut [u8]) -> std::io::Result<usize> {
  std::os::windows::fs::FileExt::seek_read(file, buf, 0)
}
