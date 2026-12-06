use std::io;

use lio::{Handle, Lio, LocalReceiver, api};

pub trait IntoStdOutput {
  type Out;
  fn into_std_output(self) -> Self::Out;
}

impl<T> IntoStdOutput for lio::Result<T> {
  type Out = io::Result<T>;
  fn into_std_output(self) -> Self::Out {
    self.map_err(io::Error::from)
  }
}

impl<T, B> IntoStdOutput for (lio::Result<T>, B) {
  type Out = (io::Result<T>, B);
  fn into_std_output(self) -> Self::Out {
    (self.0.map_err(io::Error::from), self.1)
  }
}

impl<T, B, A> IntoStdOutput for (lio::Result<T>, B, A) {
  type Out = (io::Result<T>, B, A);
  fn into_std_output(self) -> Self::Out {
    (self.0.map_err(io::Error::from), self.1, self.2)
  }
}

pub fn run<T: IntoStdOutput>(lio: &Lio, rx: LocalReceiver<T>) -> T::Out {
  loop {
    if let Some(result) = rx.try_recv() {
      return result.into_std_output();
    }
    if lio.try_run().expect("lio.try_run()") == 0 {
      lio.run().expect("lio.run()");
    }
  }
}

pub fn run_recv<T: IntoStdOutput>(
  lio: &Lio,
  receiver: &mut LocalReceiver<T>,
) -> T::Out {
  loop {
    if let Some(result) = receiver.try_recv() {
      return result.into_std_output();
    }
    if lio.try_run().expect("lio.try_run()") == 0 {
      lio.run().expect("lio.run()");
    }
  }
}

pub fn run_all<T: IntoStdOutput>(
  lio: &Lio,
  rxs: Vec<LocalReceiver<T>>,
) -> Vec<T::Out> {
  let mut results: Vec<Option<T::Out>> = Vec::with_capacity(rxs.len());
  results.resize_with(rxs.len(), || None);
  let mut remaining = rxs.len();

  while remaining > 0 {
    for (idx, rx) in rxs.iter().enumerate() {
      if results[idx].is_some() {
        continue;
      }
      if let Some(result) = rx.try_recv() {
        results[idx] = Some(result.into_std_output());
        remaining -= 1;
      }
    }

    if remaining == 0 {
      break;
    }

    if lio.try_run().expect("lio.try_run()") == 0 {
      lio.run().expect("lio.run()");
    }
  }

  results.into_iter().map(|item| item.expect("missing result")).collect()
}

pub fn write_once(
  lio: &Lio,
  fd: &Handle,
  buf: Vec<u8>,
) -> (std::io::Result<usize>, Vec<u8>) {
  let rx = api::write(fd, buf).with_lio(lio).send_local();
  run(lio, rx)
}

pub fn write_all(lio: &Lio, fd: &Handle, buf: Vec<u8>) -> io::Result<()> {
  let _ = write_all_reusing_buffer(lio, fd, buf)?;
  Ok(())
}

pub fn write_all_reusing_buffer(
  lio: &Lio,
  fd: &Handle,
  mut buf: Vec<u8>,
) -> io::Result<Vec<u8>> {
  while !buf.is_empty() {
    let (result, mut returned_buf) = write_once(lio, fd, buf);
    let n = result?;
    if n == 0 {
      return Err(io::Error::new(
        io::ErrorKind::WriteZero,
        "write returned zero before completing output",
      ));
    }
    if n >= returned_buf.len() {
      return Ok(returned_buf);
    }

    let remaining = returned_buf.len() - n;
    returned_buf.copy_within(n.., 0);
    returned_buf.truncate(remaining);
    buf = returned_buf;
  }

  Ok(buf)
}

pub fn read_to_string(lio: &Lio, path: Option<&str>) -> io::Result<String> {
  match path {
    Some(path) => {
      Ok(run(lio, lio::fs::read_to_string(path).with_lio(lio).send_local())?)
    }
    None => String::from_utf8(read_to_bytes_fd(lio, &Handle::stdin())?)
      .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err)),
  }
}

pub fn read_to_string_fd(lio: &Lio, input: &Handle) -> io::Result<String> {
  String::from_utf8(read_to_bytes_fd(lio, input)?)
    .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
}

pub fn read_to_bytes_fd(lio: &Lio, input: &Handle) -> io::Result<Vec<u8>> {
  let mut data = Vec::new();
  let mut buf = vec![0u8; 8192];
  loop {
    let rx = api::read(input, buf).with_lio(lio).send_local();
    let (result, returned_buf) = run(lio, rx);
    buf = returned_buf;

    let n = result?;
    if n == 0 {
      break;
    }
    data.extend_from_slice(&buf[..n]);
  }

  Ok(data)
}
