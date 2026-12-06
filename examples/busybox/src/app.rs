use std::io;

use lio::{DirHandle, Handle, Lio};

const APP_LIO_CAPACITY: usize = 4096;

pub struct AppContext {
  lio: Lio,
}

impl AppContext {
  pub fn new() -> io::Result<Self> {
    Ok(Self { lio: Lio::new(APP_LIO_CAPACITY)? })
  }

  pub fn lio(&self) -> &Lio {
    &self.lio
  }

  pub fn stdin(&self) -> Handle {
    Handle::stdin()
  }

  pub fn stdout(&self) -> Handle {
    Handle::stdout()
  }

  pub fn stderr(&self) -> Handle {
    Handle::stderr()
  }

  pub fn cwd(&self) -> DirHandle {
    DirHandle::cwd()
  }
}
