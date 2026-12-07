#[cfg(feature = "std")]
mod std_chan {
  use core::time::Duration;
  use std::sync::mpsc;

  use lio_core::model::{OpModel, OpStream};
  use lio_core::{Io, IoStream, Lio, Sender, Task};

  pub struct MpscSender<T>(pub mpsc::Sender<T>);

  #[inline]
  pub const fn mpsc_sender<T>(tx: mpsc::Sender<T>) -> MpscSender<T> {
    MpscSender(tx)
  }

  impl<T: Send> Sender<T> for MpscSender<T> {
    #[inline]
    fn send(self, item: T) {
      let _ = self.0.send(item);
    }
  }

  pub type StreamReceiver<T> = mpsc::Receiver<T>;

  pub struct Receiver<T> {
    rx: Option<mpsc::Receiver<T>>,
  }

  impl<T> Receiver<T> {
    fn chan(&mut self, method: &str) -> &mut mpsc::Receiver<T> {
      let Some(rx) = self.rx.as_mut() else {
        panic!(
          "lio consumer error: Tried running Receiver::{method} after it returned the result."
        );
      };
      rx
    }

    pub fn recv(mut self) -> T {
      match self.chan("recv").recv() {
        Ok(val) => val,
        Err(_) => {
          panic!("lio: the Lio was dropped before the operation completed")
        }
      }
    }

    pub fn recv_timeout(&mut self, duration: Duration) -> Option<T> {
      let start = std::time::Instant::now();
      match self.chan("recv_timeout").recv_timeout(duration) {
        Ok(val) => {
          self.rx = None;
          Some(val)
        }
        Err(mpsc::RecvTimeoutError::Timeout) => None,
        Err(mpsc::RecvTimeoutError::Disconnected) => {
          let rem = duration.saturating_sub(start.elapsed());
          if !rem.is_zero() {
            std::thread::sleep(rem);
          }
          None
        }
      }
    }

    pub fn try_recv(&mut self) -> Option<T> {
      match self.chan("try_recv").try_recv() {
        Ok(val) => {
          self.rx = None;
          Some(val)
        }
        Err(_) => None,
      }
    }
  }

  mod sealed {
    pub trait IoSealed<M> {}
    pub trait StreamSealed<S> {}
  }

  impl<M> sealed::IoSealed<M> for Io<M, Lio> {}
  impl<M> sealed::IoSealed<M> for Io<M, &Lio> {}
  impl<S> sealed::StreamSealed<S> for IoStream<S, Lio> {}
  impl<S> sealed::StreamSealed<S> for IoStream<S, &Lio> {}

  pub trait IoStdExt<M: OpModel + 'static>:
    sealed::IoSealed<M> + Sized
  {
    fn send(self) -> Receiver<M::Item>
    where
      M::Item: Send + 'static;
  }

  impl<M: OpModel + 'static> IoStdExt<M> for Io<M, Lio> {
    fn send(self) -> Receiver<M::Item>
    where
      M::Item: Send + 'static,
    {
      let (tx, rx) = mpsc::channel();
      let _ = self.send_with(MpscSender(tx));
      Receiver { rx: Some(rx) }
    }
  }

  impl<M: OpModel + 'static> IoStdExt<M> for Io<M, &Lio> {
    fn send(self) -> Receiver<M::Item>
    where
      M::Item: Send + 'static,
    {
      let (tx, rx) = mpsc::channel();
      let _ = self.send_with(MpscSender(tx));
      Receiver { rx: Some(rx) }
    }
  }

  pub trait IoStreamStdExt<S: OpStream + 'static>:
    sealed::StreamSealed<S> + Sized
  {
    fn send_with(self, sender: mpsc::Sender<S::Item>) -> Task
    where
      S::Item: Send + 'static;

    fn send(self) -> StreamReceiver<S::Item>
    where
      S::Item: Send + 'static;
  }

  impl<S: OpStream + 'static> IoStreamStdExt<S> for IoStream<S, Lio> {
    fn send_with(self, sender: mpsc::Sender<S::Item>) -> Task
    where
      S::Item: Send + 'static,
    {
      self.send_while(move |item| sender.send(item).is_ok())
    }

    fn send(self) -> StreamReceiver<S::Item>
    where
      S::Item: Send + 'static,
    {
      let (tx, rx) = mpsc::channel();
      let _ = self.send_with(tx);
      rx
    }
  }

  impl<S: OpStream + 'static> IoStreamStdExt<S> for IoStream<S, &Lio> {
    fn send_with(self, sender: mpsc::Sender<S::Item>) -> Task
    where
      S::Item: Send + 'static,
    {
      self.send_while(move |item| sender.send(item).is_ok())
    }

    fn send(self) -> StreamReceiver<S::Item>
    where
      S::Item: Send + 'static,
    {
      let (tx, rx) = mpsc::channel();
      let _ = self.send_with(tx);
      rx
    }
  }
}

#[cfg(feature = "std")]
pub use std_chan::{
  IoStdExt, IoStreamStdExt, MpscSender, Receiver, StreamReceiver, mpsc_sender,
};

#[cfg(all(test, feature = "std"))]
mod tests {
  use super::*;
  use crate::LioOsExt;
  use crate::api;
  use crate::backend::Checked;
  use crate::backend::testing::ScriptedBackend;
  use core::time::Duration;
  use lio_core::Lio;

  #[test]
  fn io_and_stream_std_channels_deliver_items() {
    let alloc = crate::alloc::global();
    let scripted = ScriptedBackend::new_in(alloc);
    let lio = Lio::new_with_backend(Checked::new(scripted.clone()), 8).unwrap();

    let mut rx = api::nop().with_lio(&lio).send();
    assert!(rx.try_recv().is_none());
    scripted.complete_ok(scripted.in_flight()[0], 0);
    assert!(lio.try_run().unwrap() > 0);

    let (tx, mpsc_rx) = std::sync::mpsc::channel();
    let _task = api::nop().with_lio(&lio).send_with(mpsc_sender(tx));
    scripted.complete_ok(scripted.in_flight()[0], 0);
    assert!(lio.try_run().unwrap() > 0);
    drop(lio);

    assert!(rx.recv().is_ok());
    assert!(mpsc_rx.try_recv().unwrap().is_ok());
  }

  #[test]
  #[cfg_attr(target_family = "wasm", ignore = "blocks a thread")]
  fn io_std_receiver_times_out_while_pending() {
    let alloc = crate::alloc::global();
    let scripted = ScriptedBackend::new_in(alloc.clone());
    let lio = Lio::new_with_backend(Checked::new(scripted.clone()), 8).unwrap();

    let mut rx = api::nop().with_lio(&lio).send();
    assert!(rx.recv_timeout(Duration::from_millis(1)).is_none());
    scripted.complete_ok(scripted.in_flight()[0], 0);
    lio.try_run().unwrap();
    assert!(rx.recv_timeout(Duration::from_millis(1)).unwrap().is_ok());

    let auto = Checked::new(ScriptedBackend::auto_in(Ok(0), alloc));
    let lio2 = Lio::new_with_backend(auto, 8).unwrap();
    let mut disconnected =
      api::sleep(Duration::from_secs(60)).with_lio(&lio2).send();
    drop(lio2);
    let t0 = std::time::Instant::now();
    assert!(disconnected.recv_timeout(Duration::from_millis(12)).is_none());
    assert!(t0.elapsed() >= Duration::from_millis(8));
    assert!(disconnected.recv_timeout(Duration::ZERO).is_none());
  }
}
