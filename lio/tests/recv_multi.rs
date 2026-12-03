#![cfg(feature = "backend_impls")]

mod common;

use std::cell::RefCell;
use std::io;
use std::net::SocketAddr;
use std::rc::Rc;
use std::time::Duration;

use lio::Lio;
use lio::api::resource::{DirectResource, Resource};
use lio::api::{
  self, IoStream, RecvBuf, ShutdownHow, SockDomain, SockProto, SockType, ops,
};
use lio::model::{Cx, Next, OpModel, OpStream, Step};

fn run_model<M>(lio: &Lio, model: M) -> M::Item
where
  M: OpModel + 'static,
{
  let out = Rc::new(RefCell::new(None));
  let slot = Rc::clone(&out);
  let _task = api::run(model).with_lio(lio).when_done(move |item| {
    *slot.borrow_mut() = Some(item);
  });
  while out.borrow().is_none() {
    lio.run_timeout(Duration::from_millis(50)).unwrap();
  }
  out.borrow_mut().take().unwrap()
}

fn bind_loopback_listener(lio: &Lio) -> (Resource, SocketAddr) {
  let sock = run_model(
    lio,
    api::socket(SockDomain::IPV4, SockType::STREAM, SockProto::TCP),
  )
  .unwrap();
  let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
  run_model(lio, api::bind(&sock, addr)).unwrap();
  run_model(lio, api::listen(&sock, 16)).unwrap();
  let bound = common::get_bound_addr(&sock);
  (sock, bound)
}

type Slot<T> = Rc<RefCell<Option<T>>>;
type CollectOut = io::Result<(Vec<u8>, usize)>;

fn tcp_pair(lio: &Lio) -> (Resource, Resource) {
  let (listener, addr) = bind_loopback_listener(lio);
  let client = run_model(
    lio,
    api::socket(SockDomain::IPV4, SockType::STREAM, SockProto::TCP),
  )
  .unwrap();
  let server_out: Slot<io::Result<(Resource, SocketAddr)>> =
    Rc::new(RefCell::new(None));
  let server_slot = Rc::clone(&server_out);
  let _accept = api::accept(&listener).with_lio(lio).when_done(move |res| {
    *server_slot.borrow_mut() = Some(res);
  });
  let connect_out: Slot<io::Result<()>> = Rc::new(RefCell::new(None));
  let connect_slot = Rc::clone(&connect_out);
  let _connect =
    api::connect(&client, addr).with_lio(lio).when_done(move |res| {
      *connect_slot.borrow_mut() = Some(res);
    });
  while server_out.borrow().is_none() || connect_out.borrow().is_none() {
    if let Some(Err(err)) = connect_out.borrow().as_ref() {
      panic!("connect failed: {err}");
    }
    if let Some(Err(err)) = server_out.borrow().as_ref() {
      panic!("accept failed: {err}");
    }
    lio.run_timeout(Duration::from_millis(50)).unwrap();
  }
  connect_out.borrow_mut().take().unwrap().unwrap();
  let (server, _) = server_out.borrow_mut().take().unwrap().unwrap();
  (client, server)
}

struct CollectAll {
  stream: IoStream<ops::RecvMulti>,
  data: Vec<u8>,
  chunks: usize,
}

impl OpModel for CollectAll {
  type Item = io::Result<(Vec<u8>, usize)>;

  fn poll(&mut self, cx: &mut Cx<'_>) -> Step<Self::Item> {
    loop {
      match self.stream.poll_next(cx) {
        Next::Pending => return Step::Pending,
        Next::Item(Ok(buf)) => {
          self.chunks += 1;
          self.data.extend_from_slice(&buf);
        }
        Next::Item(Err(err)) => return Step::Done(Err(err)),
        Next::End => {
          return Step::Done(Ok((std::mem::take(&mut self.data), self.chunks)));
        }
      }
    }
  }
}

fn send_all(lio: &Lio, sock: &Resource, mut data: &[u8]) {
  while !data.is_empty() {
    let (res, _) = run_model(lio, api::send(sock, data.to_vec(), None));
    let n = res.unwrap();
    assert!(n > 0);
    data = &data[n..];
  }
}

#[test]
fn recv_multi_receives_multiple_messages_and_ends_on_peer_close() {
  let lio = Lio::new(64).unwrap();
  let (client, server) = tcp_pair(&lio);

  let done: Slot<CollectOut> = Rc::new(RefCell::new(None));
  let slot = Rc::clone(&done);
  let _collector = api::run(CollectAll {
    stream: api::recv_multi(&server, None),
    data: Vec::new(),
    chunks: 0,
  })
  .with_lio(&lio)
  .when_done(move |res| {
    *slot.borrow_mut() = Some(res);
  });

  for msg in [b"hello".as_slice(), b" ", b"world", b"!"] {
    send_all(&lio, &client, msg);
    lio.try_run().unwrap();
  }
  run_model(&lio, api::shutdown(&client, ShutdownHow::Write)).unwrap();

  while done.borrow().is_none() {
    lio.run_timeout(Duration::from_millis(50)).unwrap();
  }
  let (bytes, chunks) = done.borrow_mut().take().unwrap().unwrap();
  assert_eq!(bytes, b"hello world!");
  assert!(chunks >= 1);
}

#[test]
fn recv_multi_large_multi_chunk_stream() {
  let lio = Lio::new(64).unwrap();
  let (client, server) = tcp_pair(&lio);

  let payload: Vec<u8> = (0..(256 * 1024)).map(|i| (i % 251) as u8).collect();
  let expected = payload.clone();

  let done: Slot<CollectOut> = Rc::new(RefCell::new(None));
  let slot = Rc::clone(&done);
  let _collector = api::run(CollectAll {
    stream: api::recv_multi(&server, None),
    data: Vec::new(),
    chunks: 0,
  })
  .with_lio(&lio)
  .when_done(move |res| {
    *slot.borrow_mut() = Some(res);
  });

  let mut offset = 0usize;
  while offset < payload.len() {
    let end = (offset + 8192).min(payload.len());
    let (res, _) =
      run_model(&lio, api::send(&client, payload[offset..end].to_vec(), None));
    let n = res.unwrap();
    assert!(n > 0);
    offset += n;
  }
  run_model(&lio, api::shutdown(&client, ShutdownHow::Write)).unwrap();

  while done.borrow().is_none() {
    lio.run_timeout(Duration::from_millis(50)).unwrap();
  }
  let (bytes, chunks) = done.borrow_mut().take().unwrap().unwrap();
  assert_eq!(bytes, expected);
  assert!(chunks >= 64);
}

#[test]
fn recv_multi_drop_stream_mid_flight_cleans_up() {
  let lio = Lio::new(64).unwrap();
  let (client, server) = tcp_pair(&lio);

  let got: Rc<RefCell<Vec<RecvBuf>>> = Rc::new(RefCell::new(Vec::new()));
  let sink = Rc::clone(&got);
  let task = api::recv_multi(&server, None).with_lio(&lio).for_each(move |r| {
    sink.borrow_mut().push(r.unwrap());
  });

  send_all(&lio, &client, b"ping");
  while got.borrow().is_empty() {
    lio.run_timeout(Duration::from_millis(50)).unwrap();
  }
  assert_eq!(got.borrow()[0].as_slice(), b"ping");

  task.cancel();
  lio.run_timeout(Duration::from_millis(20)).unwrap();
  got.borrow_mut().clear();
  drop(client);
  drop(server);
}

#[test]
fn recv_multi_works_on_accept_multi_direct_socket() {
  let lio = Lio::new(64).unwrap();
  let (listener, addr) = bind_loopback_listener(&lio);

  let accepted: Rc<RefCell<Option<DirectResource>>> =
    Rc::new(RefCell::new(None));
  let acc_slot = Rc::clone(&accepted);
  let accept_task =
    api::accept_multi_direct(&listener).with_lio(&lio).for_each(move |res| {
      *acc_slot.borrow_mut() = Some(res.unwrap());
    });

  let client = run_model(
    &lio,
    api::socket(SockDomain::IPV4, SockType::STREAM, SockProto::TCP),
  )
  .unwrap();
  run_model(&lio, api::connect(&client, addr)).unwrap();

  while accepted.borrow().is_none() {
    lio.run_timeout(Duration::from_millis(50)).unwrap();
  }
  let conn = accepted.borrow_mut().take().unwrap();
  accept_task.cancel();

  let done: Slot<CollectOut> = Rc::new(RefCell::new(None));
  let slot = Rc::clone(&done);
  let _collector = api::run(CollectAll {
    stream: api::recv_multi(&conn, None),
    data: Vec::new(),
    chunks: 0,
  })
  .with_lio(&lio)
  .when_done(move |res| {
    *slot.borrow_mut() = Some(res);
  });

  send_all(&lio, &client, b"direct-recv-multi");
  run_model(&lio, api::shutdown(&client, ShutdownHow::Write)).unwrap();

  while done.borrow().is_none() {
    lio.run_timeout(Duration::from_millis(50)).unwrap();
  }
  let (bytes, _) = done.borrow_mut().take().unwrap().unwrap();
  assert_eq!(bytes, b"direct-recv-multi");
  run_model(&lio, api::close(conn)).unwrap();
}
