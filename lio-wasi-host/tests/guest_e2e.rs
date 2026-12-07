use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::Poll;

use lio::LioOsExt;
use lio_wasi_host::bindings::Command;
use lio_wasi_host::bindings::wasi::sockets::ip_name_lookup::{
  ErrorCode as LookupError, HostWithStore as NameLookupHost,
};
use lio_wasi_host::{Engine, LioWasi, Store, WasiCtx, block_on, stats};
use wasmtime::component::{Component, Linker};

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
  fn new(prefix: &str) -> Self {
    let id = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir()
      .join(format!("lio-wasi-host-e2e-{prefix}-{}-{id}", std::process::id()));
    std::fs::create_dir_all(&path).expect("create temp dir");
    Self(path)
  }

  fn path(&self) -> &Path {
    &self.0
  }

  fn join(&self, name: &str) -> PathBuf {
    self.0.join(name)
  }
}

impl Drop for TempDir {
  fn drop(&mut self) {
    let _ = std::fs::remove_dir_all(&self.0);
  }
}

fn bench_guest_path() -> PathBuf {
  PathBuf::from(
    std::env::var("BENCH_GUEST")
      .expect("BENCH_GUEST env var must point to bench-guest.wasm"),
  )
}

#[test]
#[ignore = "run via mise run wasi-host"]
fn plain_store_fallback_read() {
  let guest = bench_guest_path();
  let dir = TempDir::new("plain-store-read");
  std::fs::write(dir.join("big.bin"), vec![0x5Au8; 256 * 1024]).unwrap();

  let lio = lio::Lio::new(4096).unwrap();
  let _installed = lio::install_global(lio.clone());

  let mut config = wasmtime::Config::new();
  config.wasm_component_model_async(true);
  let engine = wasmtime::Engine::new(&config).unwrap();
  let component = Component::from_file(&engine, &guest).unwrap();
  let mut linker = Linker::<WasiCtx>::new(&engine);
  lio_wasi_host::add_to_linker(&mut linker, |ctx| ctx).unwrap();

  // `read` on a plain `wasmtime::Store` uses copied reads and zero lent ops.
  let before = stats();
  let ctx = WasiCtx::builder()
    .args(["bench-guest".to_owned(), "read".to_owned()])
    .preopen_dir(dir.path(), "/")
    .unwrap()
    .build();
  let mut store = wasmtime::Store::new(&engine, ctx);
  let res = block_on(&lio, async {
    let command =
      Command::instantiate_async(&mut store, &component, &linker).await?;
    store
      .run_concurrent(async |store| {
        command.wasi_cli_run().call_run(store).await
      })
      .await?
  })
  .unwrap()
  .unwrap();
  assert_eq!(res, Ok(()));
  let after = stats();
  assert!(
    after.reads_copied > before.reads_copied,
    "expected copied reads on plain Store: {before:?} -> {after:?}"
  );
  assert!(
    after.writes_copied > before.writes_copied,
    "expected copied stdout write on plain Store: {before:?} -> {after:?}"
  );
  assert_eq!(after.reads_lent, before.reads_lent);
  assert_eq!(after.writes_lent, before.writes_lent);
}

#[test]
#[ignore = "run via mise run wasi-host"]
fn plain_store_fallback_tcp() {
  let guest = bench_guest_path();
  let lio = lio::Lio::new(4096).unwrap();
  let _installed = lio::install_global(lio.clone());

  let mut config = wasmtime::Config::new();
  config.wasm_component_model_async(true);
  let engine = wasmtime::Engine::new(&config).unwrap();
  let component = Component::from_file(&engine, &guest).unwrap();
  let mut linker = Linker::<WasiCtx>::new(&engine);
  lio_wasi_host::add_to_linker(&mut linker, |ctx| ctx).unwrap();

  // `tcp` on a plain `wasmtime::Store` uses copied reads and writes, zero lent.
  let before = stats();
  let ctx = WasiCtx::builder()
    .args(["bench-guest".to_owned(), "tcp".to_owned(), "262144".to_owned()])
    .allow_network(true)
    .build();
  let mut store = wasmtime::Store::new(&engine, ctx);
  let res = block_on(&lio, async {
    let command =
      Command::instantiate_async(&mut store, &component, &linker).await?;
    store
      .run_concurrent(async |store| {
        command.wasi_cli_run().call_run(store).await
      })
      .await?
  })
  .unwrap()
  .unwrap();
  assert_eq!(res, Ok(()));
  let after = stats();
  assert!(
    after.reads_copied > before.reads_copied,
    "expected copied reads for tcp on plain Store: {before:?} -> {after:?}"
  );
  assert!(
    after.writes_copied > before.writes_copied,
    "expected copied writes for tcp on plain Store: {before:?} -> {after:?}"
  );
  assert_eq!(after.reads_lent, before.reads_lent);
  assert_eq!(after.writes_lent, before.writes_lent);
}

#[test]
#[ignore = "run via mise run wasi-host"]
fn network_and_name_lookup_denied() {
  let guest = bench_guest_path();
  let lio = lio::Lio::new(4096).unwrap();
  let _installed = lio::install_global(lio.clone());

  let engine = Engine::new(wasmtime::Config::new()).unwrap();
  let component = Component::from_file(&engine, &guest).unwrap();
  let mut linker = Linker::<WasiCtx>::new(&engine);
  lio_wasi_host::add_to_linker(&mut linker, |ctx| ctx).unwrap();

  // `allow_network(false)` denies socket creation, causing `bench-guest tcp`
  // to fail.
  {
    let ctx = WasiCtx::builder()
      .args(["bench-guest".to_owned(), "tcp".to_owned(), "65536".to_owned()])
      .allow_network(false)
      .build();
    let mut store = Store::new(&engine, ctx, &lio, |ctx| ctx);
    let res = block_on(&lio, async {
      let command =
        Command::instantiate_async(&mut *store, &component, &linker).await?;
      store
        .run_concurrent(async |store| {
          command.wasi_cli_run().call_run(store).await
        })
        .await?
    })
    .unwrap();
    assert!(
      !matches!(res, Ok(Ok(()))),
      "expected guest tcp to fail when allow_network(false), got {res:?}"
    );
  }

  // `allow_name_lookup(false)` denies `resolve_addresses`.
  {
    let ctx =
      WasiCtx::builder().allow_network(true).allow_name_lookup(false).build();
    let mut store = Store::new(&engine, ctx, &lio, |ctx| ctx);
    let res = block_on(&lio, async {
      store
        .run_concurrent(async |accessor| {
          let accessor = accessor.with_getter::<LioWasi>(|c| c);
          LioWasi::resolve_addresses(&accessor, String::from("localhost")).await
        })
        .await
    })
    .unwrap()
    .unwrap()
    .unwrap();
    assert!(matches!(res, Err(LookupError::AccessDenied)));
  }
}

#[test]
#[ignore = "run via mise run wasi-host"]
fn drop_store_mid_flight_cleanly() {
  let guest = bench_guest_path();
  let lio = lio::Lio::new(4096).unwrap();
  let _installed = lio::install_global(lio.clone());

  let engine = Engine::new(wasmtime::Config::new()).unwrap();
  let component = Component::from_file(&engine, &guest).unwrap();
  let mut linker = Linker::<WasiCtx>::new(&engine);
  lio_wasi_host::add_to_linker(&mut linker, |ctx| ctx).unwrap();

  let ctx = WasiCtx::builder()
    .args(["bench-guest".to_owned(), "echo".to_owned(), "100000".to_owned()])
    .allow_network(true)
    .build();
  let mut store = Store::new(&engine, ctx, &lio, |ctx| ctx);
  let before = stats();

  let stopped_mid_flight = block_on(&lio, async {
    let command = Command::instantiate_async(&mut *store, &component, &linker)
      .await
      .unwrap();
    let mut run = std::pin::pin!(store.run_concurrent(async |store| {
      command.wasi_cli_run().call_run(store).await
    }));
    std::future::poll_fn(|cx| {
      if run.as_mut().poll(cx).is_ready() {
        return Poll::Ready(false);
      }
      if stats().reads_lent > before.reads_lent {
        return Poll::Ready(true);
      }
      Poll::Pending
    })
    .await
  })
  .unwrap();

  assert!(
    stopped_mid_flight,
    "expected to interrupt echo mid-flight while a lent read was pending"
  );
  assert!(stats().reads_lent > before.reads_lent);
  // Dropping `store` must cancel in-flight lent reads and drain cleanly.
  drop(store);
}
