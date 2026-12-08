#![allow(clippy::print_stdout, clippy::print_stderr, clippy::exit)]
//! A tour of lio's public API, one section per idea.
//!
//! Run it with `cargo run -p lio --example tour`.
//!
//! 1. The driver: [`Lio`], and installing it for the thread.
//! 2. Four ways to get a result: a callback, a channel, your own channel,
//!    and `.await`.
//! 3. Files, through the operations in [`lio::api`].
//! 4. Files, through [`lio::fs`].
//! 5. Time: `sleep`, `interval`, and a run with a timeout.
//! 6. Sockets, through [`lio::net`].
//! 7. Models: operations combined into bigger ones, with [`OpModel`].
//! 8. Capacity: what happens when the driver is full.

use std::future::{Future, IntoFuture};
use std::path::Path;
use std::pin::pin;
use std::sync::mpsc;
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use lio::api::ops::{Read, Write};
use lio::api::{self, FileMode, OpenFlags, ShutdownHow};
use lio::model::{Cx, Next, OpModel, OpStream, Step};
use lio::net::{TcpListener, TcpStream};
use lio::{
  DirHandle, Full, Handle, IntoHandle, Io, IoGlobalExt, IoStdExt, IoStream,
  IoStreamGlobalExt, Lio, LioConfig, LioOsExt, Result, fs, mpsc_sender, path,
  ready, ready_in_stream,
};

fn main() -> Result<()> {
  // ---- 1. The driver -------------------------------------------------------

  // A driver that holds up to 64 operations at once. It does nothing on its
  // own: operations move while `run`, `try_run` or `run_timeout` is called.
  let lio = Lio::new(64)?;

  // An operation is told which driver to use...
  api::nop().with_lio(&lio).when_done(|result| println!("nop: {result:?}"));
  lio.run()?;

  // ...or uses the one installed for this thread via `.on_global()`, until the
  // guard is dropped. The rest of the tour relies on that.
  let _installed = lio::install_global(lio.clone());

  let dir =
    std::env::temp_dir().join(format!("lio-tour-{}", std::process::id()));
  block_on(&lio, fs::create_dir(path(&dir), mode(0o755)).on_global())?;

  let result = tour(&lio, &dir);
  // Removes what the tour left, a few files at a time.
  block_on(&lio, fs::remove_dir_all(path(&dir)).on_global())?;
  result
}

fn tour(lio: &Lio, dir: &Path) -> Result<()> {
  results(lio, dir)?;
  files_by_operation(lio, dir)?;
  files_by_type(lio, dir)?;
  time(lio)?;
  sockets(lio)?;
  models(lio, dir)?;
  capacity()
}

// ---- 2. Four ways to get a result ------------------------------------------

fn results(lio: &Lio, dir: &Path) -> Result<()> {
  let log = fs::OpenOptions::new().append(true).create(true);
  let log = block_on(lio, log.open(path(dir.join("log.txt"))).on_global())?;

  // A callback, called by the driver's thread when the operation is done.
  // A buffer goes in by value and comes back with the result.
  api::write(&log, b"callback\n".to_vec()).on_global().when_done(
    |(result, buf)| {
      println!("callback: wrote {result:?} of {} bytes", buf.len());
    },
  );
  lio.run()?;

  // A channel lio makes for you.
  let mut receiver = api::write(&log, b"channel\n".to_vec()).on_global().send();
  let (result, _buf) = loop {
    match receiver.try_recv() {
      Some(done) => break done,
      None => lio.run()?,
    };
  };
  println!("channel: wrote {} bytes", result?);

  // A channel of your own, shared by as many operations as you like.
  let (sender, results) = mpsc::channel();
  api::nop().on_global().send_with(mpsc_sender(sender.clone()));
  api::nop().on_global().send_with(mpsc_sender(sender));
  // One run may finish several operations: it returns how many.
  let mut finished = 0;
  while finished < 2 {
    finished += lio.run()?;
  }
  assert_eq!(results.iter().count(), 2);

  // A future. Any executor will do, as long as something runs the driver:
  // `block_on`, at the end of this file, is a ten-line one.
  block_on(lio, async {
    let (result, _buf) =
      api::write(&log, b"future\n".to_vec()).on_global().await;
    println!("future: wrote {} bytes", result?);
    Ok(())
  })
}

// ---- 3. Files, operation by operation --------------------------------------

fn files_by_operation(lio: &Lio, dir: &Path) -> Result<()> {
  block_on(lio, async {
    let dir_handle = api::openat(
      &DirHandle::cwd(),
      path(dir),
      OpenFlags::READ | OpenFlags::DIRECTORY,
      mode(0),
    )
    .on_global()
    .await?;
    let dir = DirHandle::try_from_handle(&dir_handle)?;

    let flags = OpenFlags::READ | OpenFlags::WRITE | OpenFlags::CREATE;
    let file =
      api::openat(&dir, c"raw.txt", flags, mode(0o644)).on_global().await?;

    // Several buffers in one operation: a tuple, an array or a `Vec` of
    // them is written, or filled, in order.
    let parts = (b"hello, ".to_vec(), b"lio\n".to_vec());
    let (written, _parts) = api::write_at(&file, parts, 0).on_global().await;
    assert_eq!(written?, 11);
    api::fsync(&file).on_global().await?;

    // A read fills the buffer's spare capacity and sets its length.
    let (read, buf) =
      api::read_at(&file, Vec::<u8>::with_capacity(64), 0).on_global().await;
    assert_eq!(read?, 11);
    assert_eq!(buf, b"hello, lio\n");

    let stat = api::fstat(&file).on_global().await?;
    println!("raw.txt: {} bytes, {:?}", stat.size, stat.file_type);

    api::renameat(&dir, c"raw.txt", &dir, c"renamed.txt").on_global().await?;
    api::unlinkat(&dir, c"renamed.txt", api::UnlinkKind::File)
      .on_global()
      .await?;
    Ok(())
  })
}

// ---- 4. Files, through `lio::fs` -------------------------------------------

fn files_by_type(lio: &Lio, dir: &Path) -> Result<()> {
  let file_path = dir.join("notes.txt");
  block_on(lio, async {
    let file = fs::OpenOptions::new()
      .write(true)
      .create(true)
      .truncate(true)
      .open(path(&file_path))
      .on_global()
      .await?;
    let (written, _buf) =
      file.write_at(b"one\ntwo\n".to_vec(), 0).on_global().await;
    written?;
    file.sync_all().on_global().await?;
    assert_eq!(file.metadata().on_global().await?.size, 8);

    assert_eq!(
      fs::read_to_string(path(&file_path)).on_global().await?.as_str(),
      "one\ntwo\n"
    );
    assert_eq!(fs::metadata(path(&file_path)).on_global().await?.size, 8);

    // The entries were read already: this is an ordinary iterator.
    for entry in fs::read_dir(path(dir)).on_global().await? {
      println!("in the directory: {:?}", entry?.file_name());
    }
    Ok(())
  })
}

// ---- 5. Time ---------------------------------------------------------------

fn time(lio: &Lio) -> Result<()> {
  // Nothing is in flight: a run with a timeout comes back empty-handed.
  assert_eq!(lio.run_timeout(Duration::from_millis(1))?, 0);

  block_on(lio, async {
    api::sleep(Duration::from_millis(5)).on_global().await?;

    // A stream gives its items one at a time, and stops its model when it
    // is dropped.
    let mut ticks = api::interval(Duration::from_millis(2)).on_global().start();
    for _ in 0..3 {
      ticks.next().await.expect("an interval never ends")?;
    }
    Ok(())
  })
}

// ---- 6. Sockets ------------------------------------------------------------

fn sockets(lio: &Lio) -> Result<()> {
  block_on(lio, async {
    let listener =
      TcpListener::bind(([127, 0, 0, 1], 0).into()).on_global().await?;
    let addr = listener.local_addr().on_global().await?;

    // Accepting and connecting at the same time: every `Io` is a model,
    // and `lio::join!` runs models together until all are done.
    let (accepted, client) =
      lio::join!(listener.accept(), TcpStream::connect(addr)).on_global().await;
    let ((server, peer), client) = (accepted?, client?);
    println!("accepted a connection from {peer}");

    let (sent, _buf) = client.send(b"ping".to_vec()).on_global().await;
    assert_eq!(sent?, 4);
    let (received, buf) =
      server.recv(Vec::<u8>::with_capacity(16)).on_global().await;
    assert_eq!(received?, 4);
    assert_eq!(buf, b"ping");

    client.shutdown(ShutdownHow::Write).on_global().await?;
    let (received, _buf) =
      server.recv(Vec::<u8>::with_capacity(16)).on_global().await;
    assert_eq!(received?, 0, "the client is done sending");
    Ok(())
  })
}

// ---- 7. Models -------------------------------------------------------------

struct WriteAll {
  to: Handle,
  offset: u64,
  write: Io<Write<Vec<u8>>>,
}

impl WriteAll {
  fn new(to: &Handle, data: Vec<u8>) -> Self {
    let write = api::write_at(to, data, 0);
    Self { to: to.clone(), offset: 0, write }
  }
}

impl OpModel for WriteAll {
  type Item = Result<u64>;

  fn poll<'a>(&mut self, mut cx: Cx<'a>) -> Step<'a, Self::Item> {
    loop {
      let (result, mut buf) = ready!(cx, self.write);
      let written = match result {
        Ok(written) => written,
        Err(err) => return Step::Done(Err(err), cx),
      };
      self.offset += written as u64;
      buf.drain(..written);
      if buf.is_empty() {
        return Step::Done(Ok(self.offset), cx);
      }
      self.write = api::write_at(&self.to, buf, self.offset);
    }
  }
}

struct Chunks {
  from: Handle,
  offset: u64,
  read: Io<Read<Vec<u8>>>,
  failed: bool,
}

impl Chunks {
  const SIZE: usize = 4;

  fn new(from: &Handle) -> Self {
    let read = api::read_at(from, Vec::<u8>::with_capacity(Self::SIZE), 0);
    Self { from: from.clone(), offset: 0, read, failed: false }
  }
}

impl OpStream for Chunks {
  type Item = Result<Vec<u8>>;

  fn poll_next<'a>(&mut self, mut cx: Cx<'a>) -> Next<'a, Self::Item> {
    if self.failed {
      return Next::End(cx);
    }
    let (result, chunk) = ready_in_stream!(cx, self.read);
    match result {
      Ok(0) => Next::End(cx),
      Ok(n) => {
        self.offset += n as u64;
        let next = Vec::<u8>::with_capacity(Self::SIZE);
        self.read = api::read_at(&self.from, next, self.offset);
        Next::Item(Ok(chunk), cx)
      }
      Err(err) => {
        self.failed = true;
        Next::Item(Err(err), cx)
      }
    }
  }
}

fn models(lio: &Lio, dir: &Path) -> Result<()> {
  let open = |name: &str| {
    fs::OpenOptions::new()
      .read(true)
      .write(true)
      .create(true)
      .open(path(dir.join(name)))
      .on_global()
  };

  block_on(lio, async {
    let (source, copy) = (open("source.txt").await?, open("copy.txt").await?);
    let (source, copy) = (source.into_handle(), copy.into_handle());

    let written = Io::new(WriteAll::new(&source, b"0123456789".to_vec()))
      .on_global()
      .await?;
    assert_eq!(written, 10);

    let (copied, stat) =
      lio::join!(lio::io::copy(&source, &copy), api::fstat(&source))
        .on_global()
        .await;
    assert_eq!((copied?, stat?.size), (10, 10));

    let mut chunks = IoStream::new(Chunks::new(&copy)).on_global().start();
    let mut text = Vec::new();
    while let Some(chunk) = chunks.next().await {
      text.extend(chunk?);
    }
    assert_eq!(text, b"0123456789");
    Result::Ok(())
  })?;

  let ticks = api::interval(Duration::from_millis(1));
  let task = ticks.with_lio(lio).for_each(|tick| println!("tick: {tick:?}"));
  lio.run()?;
  lio.run()?;
  task.cancel();
  Ok(())
}

fn capacity() -> Result<()> {
  let small = Lio::new(1)?;
  let (sender, results) = mpsc::channel();

  api::sleep(Duration::from_millis(1))
    .with_lio(&small)
    .try_send_with(mpsc_sender(sender.clone()))
    .expect("first slot fits");
  assert!(small.is_full());
  let rejected = api::sleep(Duration::from_millis(1))
    .with_lio(&small)
    .try_send_with(mpsc_sender(sender.clone()));
  assert!(matches!(rejected, Err(Full(_))));
  while results.try_iter().count() == 0 {
    small.run()?;
  }
  assert!(!small.is_full());

  let growable =
    Lio::with_config(LioConfig::with_capacity(1).growable_tasks(true))?;
  api::sleep(Duration::from_millis(1))
    .with_lio(&growable)
    .send_with(mpsc_sender(sender.clone()));
  api::sleep(Duration::from_millis(1))
    .with_lio(&growable)
    .send_with(mpsc_sender(sender));
  while results.try_iter().count() == 0 {
    growable.run()?;
  }
  while results.try_iter().count() == 0 {
    growable.run()?;
  }
  Ok(())
}

// ---- Helpers ---------------------------------------------------------------

/// Runs `future` to completion, running the driver whenever it is waiting.
fn block_on<F: IntoFuture>(lio: &Lio, future: F) -> F::Output {
  let mut future = pin!(future.into_future());
  let mut cx = Context::from_waker(Waker::noop());
  loop {
    if let Poll::Ready(output) = future.as_mut().poll(&mut cx) {
      return output;
    }
    lio.run().expect("the driver failed");
  }
}

const fn mode(octal: u32) -> FileMode {
  FileMode::from_octal(octal).expect("permission bits only")
}
