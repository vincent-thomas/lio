//! One query to one nameserver: over UDP, then over TCP if the answer did
//! not fit, within a timeout.

use std::{
  collections::hash_map::RandomState, hash::BuildHasher, io, mem,
  net::SocketAddr, time::Duration,
};

use crate::proto::op::{Edns, Message, MessageType, Query, ResponseCode};
use lio::{
  BufResult, ErrorKind, ErrorStdExt, Handle, Io,
  api::{self, SockDomain, SockProto, SockType, ops},
  chain::{Chain, chain},
  model::{Cx, OpModel, Parked, Step, Timed},
  sync::{Either, select},
  time::Instant,
};

use crate::Error;

const UDP_PAYLOAD: u16 = 1232;
const UDP_RECV: usize = 4096;
const TCP_RECV: usize = 4096;

type UdpChainOp = Io<
  Chain<(
    Io<ops::Socket>,
    Io<ops::Connect>,
    Io<ops::Send<Vec<u8>>>,
    Io<ops::Recv<Vec<u8>>>,
  )>,
>;

type TcpChainOp =
  Io<Chain<(Io<ops::Socket>, Io<ops::Connect>, Io<ops::Send<Vec<u8>>>)>>;

type TcpChainOut =
  (lio::Result<Handle>, lio::Result<()>, BufResult<usize, Vec<u8>>);

pub struct Exchange {
  server: SocketAddr,
  query: Query,
  id: u16,
  bytes: Vec<u8>,
  timeout: Duration,
  state: State,
}

enum State {
  Start,
  UdpChain {
    socket: Handle,
    chain: Box<UdpChainOp>,
    deadline: Instant,
  },
  UdpRetry {
    socket: Handle,
    recv: Io<Timed<ops::Recv<Vec<u8>>>>,
    deadline: Instant,
  },
  TcpChain {
    socket: Handle,
    chain: Box<Option<TcpChainOp>>,
    timer: Option<Io<ops::Sleep>>,
  },
  TcpSend {
    socket: Handle,
    send: Option<Io<ops::Send<Vec<u8>>>>,
    timer: Option<Io<ops::Sleep>>,
  },
  TcpRecv {
    socket: Handle,
    recv: Option<Io<ops::Recv<Vec<u8>>>>,
    got: Vec<u8>,
    timer: Option<Io<ops::Sleep>>,
  },
  Finished,
}

enum Advance<'a> {
  Next(State, Cx<'a>),
  Wait(State, Parked<'a>),
  Done(Result<Message, Error>, Cx<'a>),
}

impl Exchange {
  pub(crate) fn new(
    server: SocketAddr,
    query: Query,
    timeout: Duration,
  ) -> Result<Self, Error> {
    let mut message = Message::query();
    message.metadata.id = next_query_id();
    message.metadata.recursion_desired = true;
    message.add_query(query.clone());
    let mut edns = Edns::new();
    edns.set_max_payload(UDP_PAYLOAD);
    message.set_edns(edns);
    let bytes = message.to_vec().map_err(Error::Encode)?;
    Ok(Self {
      server,
      query,
      id: message.metadata.id,
      bytes,
      timeout,
      state: State::Start,
    })
  }

  fn answers(&self, message: &Message) -> bool {
    let question = match message.queries.as_slice() {
      [question] => question == &self.query,
      [] => message.metadata.response_code != ResponseCode::NoError,
      _ => false,
    };
    message.metadata.id == self.id
      && message.metadata.message_type == MessageType::Response
      && question
  }

  fn start_udp(&self, cx: &Cx<'_>) -> State {
    let server = self.server;
    let bytes = self.bytes.clone();
    let timeout = self.timeout;
    let deadline = cx.now().saturating_add(timeout);
    let (socket, chain) = chain().with_handle_in(
      cx.alloc(),
      api::socket(domain(server), SockType::DGRAM, SockProto::UDP),
      |sock, c| {
        let chain = c
          .push(api::connect(&sock, server))
          .push(api::send(&sock, bytes, None))
          .push(api::recv(&sock, Vec::with_capacity(UDP_RECV), None))
          .step_timeout(timeout)
          .build();
        (sock, chain)
      },
    );
    State::UdpChain { socket, chain: Box::new(chain), deadline }
  }

  #[allow(clippy::unused_self)]
  fn retry_udp<'a>(
    &self,
    socket: Handle,
    mut buf: Vec<u8>,
    deadline: Instant,
    cx: Cx<'a>,
  ) -> Advance<'a> {
    let Some(remaining) =
      deadline.checked_duration_since(cx.now()).filter(|d| !d.is_zero())
    else {
      return Advance::Done(Err(Error::Timeout), cx);
    };
    buf.clear();
    let recv = api::recv(&socket, buf, None).timeout(remaining);
    Advance::Next(State::UdpRetry { socket, recv, deadline }, cx)
  }

  fn handle_udp_datagram<'a>(
    &self,
    len: usize,
    buf: Vec<u8>,
    socket: Handle,
    deadline: Instant,
    cx: Cx<'a>,
  ) -> Advance<'a> {
    let Some(message) = buf
      .get(..len)
      .and_then(|datagram| Message::from_vec(datagram).ok())
      .filter(|message| self.answers(message))
    else {
      return self.retry_udp(socket, buf, deadline, cx);
    };
    if !message.metadata.truncation {
      return Advance::Done(Ok(message), cx);
    }
    self.start_tcp(cx)
  }

  fn start_tcp<'a>(&self, cx: Cx<'a>) -> Advance<'a> {
    let Ok(len) = u16::try_from(self.bytes.len()) else {
      return Advance::Done(
        Err(Error::Io(io::Error::new(
          io::ErrorKind::InvalidInput,
          "query longer than a DNS message can be",
        ))),
        cx,
      );
    };
    let mut framed = Vec::with_capacity(2 + self.bytes.len());
    framed.extend_from_slice(&len.to_be_bytes());
    framed.extend_from_slice(&self.bytes);
    let server = self.server;
    let (socket, chain) = chain().with_handle_in(
      cx.alloc(),
      api::socket(domain(server), SockType::STREAM, SockProto::TCP),
      |sock, c| {
        let chain = c
          .push(api::connect(&sock, server))
          .push(api::send(&sock, framed, None))
          .build();
        (sock, chain)
      },
    );
    Advance::Next(
      State::TcpChain {
        socket,
        chain: Box::new(Some(chain)),
        timer: Some(api::sleep(self.timeout)),
      },
      cx,
    )
  }

  fn advance_udp_chain<'a>(
    &self,
    socket: Handle,
    mut chain: Box<UdpChainOp>,
    deadline: Instant,
    cx: Cx<'a>,
  ) -> Advance<'a> {
    match chain.poll(cx) {
      Step::Pending(p) => {
        Advance::Wait(State::UdpChain { socket, chain, deadline }, p)
      }
      Step::Done(
        (sock_res, conn_res, (send_res, _), (recv_res, buf)),
        next_cx,
      ) => {
        if let Err(err) =
          sock_res.map(|_| ()).and(conn_res).and_then(|()| send_res.map(|_| ()))
        {
          return Advance::Done(Err(Error::Io(err.into_io_error())), next_cx);
        }
        match recv_res {
          Ok(len) => {
            self.handle_udp_datagram(len, buf, socket, deadline, next_cx)
          }
          Err(err) => Advance::Done(Err(map_recv_error(err)), next_cx),
        }
      }
    }
  }

  fn advance_udp_retry<'a>(
    &self,
    socket: Handle,
    mut recv: Io<Timed<ops::Recv<Vec<u8>>>>,
    deadline: Instant,
    cx: Cx<'a>,
  ) -> Advance<'a> {
    match recv.poll(cx) {
      Step::Pending(p) => {
        Advance::Wait(State::UdpRetry { socket, recv, deadline }, p)
      }
      Step::Done((Ok(len), buf), next_cx) => {
        self.handle_udp_datagram(len, buf, socket, deadline, next_cx)
      }
      Step::Done((Err(err), _), next_cx) => {
        Advance::Done(Err(map_recv_error(err)), next_cx)
      }
    }
  }

  #[allow(clippy::unused_self)]
  fn advance_tcp_chain<'a>(
    &self,
    socket: Handle,
    mut chain: Box<Option<TcpChainOp>>,
    mut timer: Option<Io<ops::Sleep>>,
    cx: Cx<'a>,
  ) -> Advance<'a> {
    let step = select((&mut *chain, &mut timer)).poll(cx);
    match step {
      Step::Pending(p) => {
        Advance::Wait(State::TcpChain { socket, chain, timer }, p)
      }
      Step::Done(Either::Left(out), next_cx) => {
        finish_tcp_chain(socket, out, timer, next_cx)
      }
      Step::Done(Either::Right(res), next_cx) => {
        Advance::Done(Err(map_timer_result(res)), next_cx)
      }
    }
  }

  #[allow(clippy::unused_self)]
  fn advance_tcp_send<'a>(
    &self,
    socket: Handle,
    mut send: Option<Io<ops::Send<Vec<u8>>>>,
    mut timer: Option<Io<ops::Sleep>>,
    cx: Cx<'a>,
  ) -> Advance<'a> {
    let step = select((&mut send, &mut timer)).poll(cx);
    match step {
      Step::Pending(p) => {
        Advance::Wait(State::TcpSend { socket, send, timer }, p)
      }
      Step::Done(Either::Left((send_res, rest)), next_cx) => {
        handle_tcp_send(socket, send_res, rest, timer, next_cx)
      }
      Step::Done(Either::Right(res), next_cx) => {
        Advance::Done(Err(map_timer_result(res)), next_cx)
      }
    }
  }

  fn advance_tcp_recv<'a>(
    &self,
    socket: Handle,
    mut recv: Option<Io<ops::Recv<Vec<u8>>>>,
    got: Vec<u8>,
    mut timer: Option<Io<ops::Sleep>>,
    cx: Cx<'a>,
  ) -> Advance<'a> {
    let step = select((&mut recv, &mut timer)).poll(cx);
    match step {
      Step::Pending(p) => {
        Advance::Wait(State::TcpRecv { socket, recv, got, timer }, p)
      }
      Step::Done(Either::Left((result, buf)), next_cx) => {
        self.handle_tcp_recv(socket, result, buf, got, timer, next_cx)
      }
      Step::Done(Either::Right(res), next_cx) => {
        Advance::Done(Err(map_timer_result(res)), next_cx)
      }
    }
  }

  fn handle_tcp_recv<'a>(
    &self,
    socket: Handle,
    result: lio::Result<usize>,
    mut buf: Vec<u8>,
    mut got: Vec<u8>,
    timer: Option<Io<ops::Sleep>>,
    cx: Cx<'a>,
  ) -> Advance<'a> {
    let len = match result {
      Ok(0) => {
        return Advance::Done(
          Err(Error::Io(io::ErrorKind::UnexpectedEof.into())),
          cx,
        );
      }
      Ok(len) => len,
      Err(err) => {
        return Advance::Done(Err(Error::Io(err.into_io_error())), cx);
      }
    };
    let chunk = buf.get(..len).unwrap_or(&buf);
    let data = if got.is_empty() {
      chunk
    } else {
      got.extend_from_slice(chunk);
      got.as_slice()
    };
    let framed = match data {
      [hi, lo, rest @ ..] => {
        rest.get(..usize::from(u16::from_be_bytes([*hi, *lo])))
      }
      _ => None,
    };
    let Some(framed) = framed else {
      if got.is_empty() {
        got.extend_from_slice(chunk);
      }
      buf.clear();
      let recv = Some(api::recv(&socket, buf, None));
      return Advance::Next(State::TcpRecv { socket, recv, got, timer }, cx);
    };
    match Message::from_vec(framed) {
      Ok(message) if self.answers(&message) => Advance::Done(Ok(message), cx),
      Ok(_) => {
        Advance::Done(Err(invalid_data("the answer is to another query")), cx)
      }
      Err(err) => Advance::Done(Err(invalid_data(err.to_string())), cx),
    }
  }

  fn advance<'a>(&mut self, state: State, cx: Cx<'a>) -> Advance<'a> {
    match state {
      State::Start => {
        let next = self.start_udp(&cx);
        Advance::Next(next, cx)
      }
      State::UdpChain { socket, chain, deadline } => {
        self.advance_udp_chain(socket, chain, deadline, cx)
      }
      State::UdpRetry { socket, recv, deadline } => {
        self.advance_udp_retry(socket, recv, deadline, cx)
      }
      State::TcpChain { socket, chain, timer } => {
        self.advance_tcp_chain(socket, chain, timer, cx)
      }
      State::TcpSend { socket, send, timer } => {
        self.advance_tcp_send(socket, send, timer, cx)
      }
      State::TcpRecv { socket, recv, got, timer } => {
        self.advance_tcp_recv(socket, recv, got, timer, cx)
      }
      State::Finished => unreachable!("Exchange: polled after it finished"),
    }
  }
}

impl OpModel for Exchange {
  type Item = Result<Message, Error>;

  fn poll<'a>(&mut self, mut cx: Cx<'a>) -> Step<'a, Self::Item> {
    loop {
      let state = mem::replace(&mut self.state, State::Finished);
      match self.advance(state, cx) {
        Advance::Next(next, next_cx) => {
          self.state = next;
          cx = next_cx;
        }
        Advance::Wait(waiting, parked) => {
          self.state = waiting;
          return Step::Pending(parked);
        }
        Advance::Done(result, next_cx) => return Step::Done(result, next_cx),
      }
    }
  }
}

fn finish_tcp_chain(
  socket: Handle,
  out: TcpChainOut,
  timer: Option<Io<ops::Sleep>>,
  cx: Cx<'_>,
) -> Advance<'_> {
  let (sock_res, conn_res, (send_res, rest)) = out;
  if let Err(err) = sock_res.map(|_| ()).and(conn_res) {
    return Advance::Done(Err(Error::Io(err.into_io_error())), cx);
  }
  handle_tcp_send(socket, send_res, rest, timer, cx)
}

fn next_query_id() -> u16 {
  let [a, b, ..] = RandomState::new().hash_one(0u8).to_ne_bytes();
  u16::from_ne_bytes([a, b])
}

fn handle_tcp_send(
  socket: Handle,
  send_res: lio::Result<usize>,
  mut rest: Vec<u8>,
  timer: Option<Io<ops::Sleep>>,
  cx: Cx<'_>,
) -> Advance<'_> {
  match send_res {
    Ok(0) => Advance::Done(Err(Error::Io(io::ErrorKind::WriteZero.into())), cx),
    Ok(written) if written < rest.len() => {
      rest.drain(..written);
      let send = Some(api::send(&socket, rest, None));
      Advance::Next(State::TcpSend { socket, send, timer }, cx)
    }
    Ok(_) => {
      let recv = Some(api::recv(&socket, Vec::with_capacity(TCP_RECV), None));
      Advance::Next(State::TcpRecv { socket, recv, got: Vec::new(), timer }, cx)
    }
    Err(err) => Advance::Done(Err(Error::Io(err.into_io_error())), cx),
  }
}

fn map_timer_result(res: lio::Result<()>) -> Error {
  match res {
    Ok(()) => Error::Timeout,
    Err(err) => Error::Io(err.into_io_error()),
  }
}

fn map_recv_error(err: lio::Error) -> Error {
  if err.kind() == ErrorKind::TimedOut {
    Error::Timeout
  } else {
    Error::Io(err.into_io_error())
  }
}

const fn domain(server: SocketAddr) -> SockDomain {
  match server {
    SocketAddr::V4(_) => SockDomain::IPV4,
    SocketAddr::V6(_) => SockDomain::IPV6,
  }
}

fn invalid_data(msg: impl Into<String>) -> Error {
  Error::Io(io::Error::new(io::ErrorKind::InvalidData, msg.into()))
}

#[cfg(test)]
mod tests {
  use std::{
    collections::HashSet,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    str::FromStr,
    time::Duration,
  };

  use ::hickory_proto::rr::{Name, RecordType};

  use super::*;

  #[test]
  fn query_ids_are_randomized() {
    let server = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 53);
    let query =
      Query::query(Name::from_str("example.com.").unwrap(), RecordType::A);
    let ids: HashSet<u16> = (0..16)
      .map(|_| {
        let exchange =
          Exchange::new(server, query.clone(), Duration::from_secs(1)).unwrap();
        let decoded = Message::from_vec(&exchange.bytes).unwrap();
        assert_eq!(decoded.metadata.id, exchange.id);
        exchange.id
      })
      .collect();
    assert!(ids.len() > 1);
  }
}
