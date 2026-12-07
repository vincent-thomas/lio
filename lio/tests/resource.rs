mod common;

use common::{file_resource, temp_path};
use lio::HandleSharedExt;

#[test]
fn will_close() {
  let path = temp_path("close_basic.txt");

  // Open a file
  let resource = file_resource(std::fs::File::create(&path).unwrap());

  assert!(resource.will_close());

  let _r2 = resource.clone();

  assert!(!resource.will_close());
  assert!(!_r2.will_close());
  drop(_r2);

  assert!(resource.will_close());

  drop(resource);

  std::fs::remove_file(&path).ok();
}

#[test]
fn shared_handle_transfers_across_threads() {
  let path = temp_path("shared_transfer.txt");
  std::fs::write(&path, b"shared").unwrap();

  let handle = file_resource(std::fs::File::open(&path).unwrap());
  let shared =
    handle.into_shared().expect("OS handle converts to SharedHandle");

  let joined = std::thread::spawn(move || {
    let local = shared.into_local().expect("SharedHandle converts back");
    assert!(local.will_close());
  })
  .join();
  assert!(joined.is_ok());

  std::fs::remove_file(&path).ok();
}
