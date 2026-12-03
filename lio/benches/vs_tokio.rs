//! lio next to tokio, on the same loopback workloads.
//!
//! Each group is one workload. Inside it, `lio-<backend>/qd_N` runs it on
//! every real lio backend this host has, and `tokio/qd_N` runs it on a tokio
//! current-thread runtime, which is the tokio shape that matches a single
//! lio driver. One iteration is `qd` transfers in flight at once, run until
//! all of them have completed. Throughput is transfers per second.
//!
//! - `vs_tokio/udp_64` — one 64-byte datagram over a connected UDP pair: a
//!   recv and a send. lio posts both with `when_done` callbacks and calls
//!   `run` until they finish. tokio awaits `recv` and `send` together.
//! - `vs_tokio/tcp_64` — the same 64 bytes over a connected TCP pair.
//! - `vs_tokio/read_4k` — one 4 KiB `read_at` from offset 0 of a cached
//!   file. tokio has no asynchronous file I/O, so its side is what
//!   `tokio::fs` does underneath: a `pread` on the blocking pool through
//!   `spawn_blocking`.
//!
//! Sockets, files, buffers and runtimes are made before timing, every
//! side's sockets in turn (see [`socket_pairs`]). Both sides check every
//! result. The tokio side boxes one future per transfer, as lio
//! boxes one callback per operation.
//!
//! ```text
//! cargo bench -p lio --bench vs_tokio
//! cargo bench -p lio --bench vs_tokio -- udp_64
//! ```
//!
//! On a busy machine, separate runs drift more than the difference being
//! measured. `VS_TOKIO_INTERLEAVE=<rounds>` instead alternates lio (its
//! default backend) and tokio round by round in one process and prints the
//! median ratio of each pair of rounds; see [`interleaved`].

use std::cell::{Cell, RefCell};
use std::fs::File;
use std::future::{Future, poll_fn};
use std::io::Write as _;
use std::net::{TcpListener, TcpStream, UdpSocket};
use std::path::PathBuf;
use std::pin::Pin;
use std::rc::Rc;
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;

use criterion::{
  BenchmarkGroup, BenchmarkId, Criterion, Throughput, measurement::WallTime,
};
use lio::api::resource::Resource;
use lio::{Lio, api};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::runtime::Runtime;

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
      .join(format!("lio-vs-tokio-{}.bin", std::process::id()));
    let mut file = File::create(&path).unwrap();
    file.write_all(&[PAYLOAD_BYTE; FILE_LEN]).unwrap();
    file.sync_all().unwrap();
    Self(path)
  }
  fn open(&self) -> File {
    File::open(&self.0).unwrap()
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
      Lio::new_with_backend(
        lio::backend::impls::IoUring::with_config(
          lio::backend::impls::IoUringConfig::throughput(),
        ),
        cap,
      )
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
      Lio::new_with_backend(
        lio::backend::impls::Poller::with_config(
          lio::backend::impls::PollerConfig::low_latency(),
        ),
        cap,
      )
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
      eprintln!("vs_tokio: skipping lio-{name}: {err}");
      false
    }
  });
  backends
}

/// Every lio backend and tokio on `workload`, at every depth.
///
/// Criterion calls a closure only for a selected benchmark, once per
/// sample. At a depth, the first call makes the fixtures of every side
/// together, from [`socket_pairs`].
fn bench_sockets(
  group: &mut BenchmarkGroup<'_, WallTime>,
  workload: Workload,
  backends: &[(&'static str, MakeLio)],
) {
  for depth in QUEUE_DEPTHS {
    group.throughput(Throughput::Elements(depth as u64));
    let fixtures: RefCell<Option<(Vec<LioSockets>, TokioBatch)>> =
      RefCell::new(None);
    let make = || {
      let mut pairs = socket_pairs(workload, depth, backends.len() + 1);
      let tokio = pairs.pop().unwrap();
      let lio = backends
        .iter()
        .zip(pairs)
        .map(|((_, make), pairs)| lio_sockets(make(depth * 2).unwrap(), pairs))
        .collect();
      (lio, tokio_sockets(workload, tokio))
    };
    let qd = format!("qd_{depth}");
    for (i, (name, _)) in backends.iter().enumerate() {
      group.bench_function(BenchmarkId::new(format!("lio-{name}"), &qd), |b| {
        let mut fixtures = fixtures.borrow_mut();
        let sockets = &fixtures.get_or_insert_with(make).0[i];
        b.iter(|| sockets.batch())
      });
    }
    group.bench_function(BenchmarkId::new("tokio", &qd), |b| {
      let mut fixtures = fixtures.borrow_mut();
      let batch = &mut fixtures.get_or_insert_with(make).1;
      b.iter(&mut **batch)
    });
  }
}

/// Every lio backend and tokio reading a file, at every depth.
fn bench_read(
  group: &mut BenchmarkGroup<'_, WallTime>,
  backends: &[(&'static str, MakeLio)],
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
    let mut state = None;
    group.bench_function(BenchmarkId::new("tokio", &qd), |b| {
      let (rt, file, buffers) = state.get_or_insert_with(|| {
        let rt = runtime();
        let file = Arc::new(file.open());
        let mut buffers: Vec<_> =
          (0..depth).map(|_| vec![0; FILE_LEN]).collect();
        for _ in 0..8 {
          rt.block_on(tokio_read(&file, &mut buffers));
        }
        (rt, file, buffers)
      });
      b.iter(|| rt.block_on(tokio_read(file, buffers)))
    });
  }
}

// ---------------------------------------------------------------------------
// tokio side
// ---------------------------------------------------------------------------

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

struct TokioPair<S> {
  sender: S,
  receiver: S,
  send_buf: Vec<u8>,
  recv_buf: Vec<u8>,
}

impl<S> TokioPair<S> {
  fn new(sender: S, receiver: S) -> Self {
    Self {
      sender,
      receiver,
      send_buf: vec![PAYLOAD_BYTE; PAYLOAD],
      recv_buf: vec![0; PAYLOAD],
    }
  }
}

fn check_recv(n: std::io::Result<usize>, buf: &[u8]) {
  assert_eq!(n.unwrap(), PAYLOAD);
  assert_eq!(buf[0], PAYLOAD_BYTE);
  assert_eq!(buf[PAYLOAD - 1], PAYLOAD_BYTE);
}

async fn tokio_udp(pairs: &mut [TokioPair<tokio::net::UdpSocket>]) {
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

async fn tokio_tcp(pairs: &mut [TokioPair<tokio::net::TcpStream>]) {
  join_all(
    pairs
      .iter_mut()
      .map(|p| async move {
        let TokioPair { sender, receiver, send_buf, recv_buf } = p;
        let (r, s) =
          tokio::join!(receiver.read(recv_buf), sender.write(send_buf));
        check_recv(r, recv_buf);
        assert_eq!(s.unwrap(), PAYLOAD);
      })
      .collect(),
  )
  .await
}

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
    assert_eq!(n.unwrap(), FILE_LEN);
    assert_eq!(buf[0], PAYLOAD_BYTE);
    assert_eq!(buf[FILE_LEN - 1], PAYLOAD_BYTE);
    buffers.push(buf);
  }
}

fn runtime() -> Runtime {
  tokio::runtime::Builder::new_current_thread().enable_io().build().unwrap()
}

/// What runs one batch of a tokio fixture.
type TokioBatch = Box<dyn FnMut()>;

/// `pairs` on a runtime of their own, warmed up.
fn tokio_sockets(workload: Workload, pairs: Vec<StdPair>) -> TokioBatch {
  let rt = runtime();
  let mut batch: TokioBatch = match workload {
    Workload::Udp => {
      let mut pairs: Vec<_> = rt.block_on(async {
        pairs
          .into_iter()
          .map(|pair| {
            let StdPair::Udp(a, b) = pair else {
              unreachable!("a UDP workload is made of UDP pairs")
            };
            TokioPair::new(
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
        pairs
          .into_iter()
          .map(|pair| {
            let StdPair::Tcp(a, b) = pair else {
              unreachable!("a TCP workload is made of TCP pairs")
            };
            TokioPair::new(
              tokio::net::TcpStream::from_std(a).unwrap(),
              tokio::net::TcpStream::from_std(b).unwrap(),
            )
          })
          .collect()
      });
      Box::new(move || rt.block_on(tokio_tcp(&mut pairs)))
    }
  };
  for _ in 0..8 {
    batch();
  }
  batch
}

// ---------------------------------------------------------------------------

/// A socket workload: what a pair of sockets carries.
#[derive(Clone, Copy)]
enum Workload {
  Udp,
  Tcp,
}

/// Runs lio and tokio in alternating rounds, in one process, and prints
/// the median of the per-round ratios.
///
/// Separate Criterion runs drift on a busy machine: the scheduler moves the
/// process between core types, and loopback delivery runs on a kernel
/// thread of its own. A drift lasting longer than a round shifts both sides
/// alike, so the ratio of neighboring rounds is what is compared.
///
/// ```text
/// VS_TOKIO_INTERLEAVE=40 cargo bench -p lio --bench vs_tokio
/// VS_TOKIO_INTERLEAVE=40 VS_TOKIO_FILTER=tcp_64/qd_256 cargo bench -p lio --bench vs_tokio
/// ```
fn interleaved(rounds: usize) {
  const ROUND: Duration = Duration::from_millis(25);
  let filter = std::env::var("VS_TOKIO_FILTER").unwrap_or_default();
  let median = |values: &mut Vec<f64>| {
    values.sort_by(f64::total_cmp);
    values[values.len() / 2]
  };
  println!(
    "{:8} {:>7} {:>12} {:>12} {:>10}",
    "workload", "depth", "lio us", "tokio us", "lio/tokio"
  );
  for (workload, name) in [(Workload::Udp, "udp_64"), (Workload::Tcp, "tcp_64")]
  {
    for depth in QUEUE_DEPTHS {
      if !filter.is_empty() && !format!("{name}/qd_{depth}").contains(&filter) {
        continue;
      }
      let mut pairs = socket_pairs(workload, depth, 2);
      let mut tokio = tokio_sockets(workload, pairs.pop().unwrap());
      let lio = lio_sockets(Lio::new(depth * 2).unwrap(), pairs.pop().unwrap());
      // Enough batches for a round of about ROUND on the slower side.
      let started = std::time::Instant::now();
      lio.batch();
      tokio();
      let batches = (ROUND.as_secs_f64() / started.elapsed().as_secs_f64())
        .ceil()
        .max(1.0) as usize;
      let time = |run: &mut dyn FnMut()| {
        let started = std::time::Instant::now();
        for _ in 0..batches {
          run();
        }
        started.elapsed().as_secs_f64() * 1e6 / batches as f64
      };
      let (mut lio_us, mut tokio_us, mut ratios) =
        (Vec::new(), Vec::new(), Vec::new());
      for round in 0..rounds {
        // Each goes first in every other round.
        let (l, t) = if round % 2 == 0 {
          let l = time(&mut || lio.batch());
          (l, time(&mut *tokio))
        } else {
          let t = time(&mut *tokio);
          (time(&mut || lio.batch()), t)
        };
        lio_us.push(l);
        tokio_us.push(t);
        ratios.push(l / t);
      }
      println!(
        "{name:8} {:>7} {:>12.2} {:>12.2} {:>10.3}",
        format!("qd_{depth}"),
        median(&mut lio_us),
        median(&mut tokio_us),
        median(&mut ratios),
      );
    }
  }
}

fn main() {
  if let Ok(rounds) = std::env::var("VS_TOKIO_INTERLEAVE") {
    interleaved(rounds.parse().unwrap());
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
    let mut group = criterion.benchmark_group(format!("vs_tokio/{name}"));
    bench_sockets(&mut group, workload, &backends);
    group.finish();
  }
  let mut group = criterion.benchmark_group("vs_tokio/read_4k");
  bench_read(&mut group, &backends, &file);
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
