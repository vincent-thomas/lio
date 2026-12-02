//! One query to one nameserver: over UDP, then over TCP if the answer did
//! not fit, within a timeout.

use std::{
  io, mem,
  net::SocketAddr,
  time::{Duration, Instant},
};

use hickory_proto::op::{Edns, Message, MessageType, Query, ResponseCode};
use lio::{
  BufResult,
  api::{
    self, Io, SockDomain, SockProto, SockType, ops, resource::DirectResource,
  },
  model::{Cx, OpModel, Step, Ticket},
};

use crate::Error;

const UDP_PAYLOAD: u16 = 1232;
const UDP_RECV: usize = 4096;
const TCP_RECV: usize = 4096;

type UdpChainOut = (
  io::Result<()>,
  io::Result<()>,
  BufResult<usize, Vec<u8>>,
  BufResult<usize, Vec<u8>>,
  io::Result<DirectResource>,
);

type TcpChainOut = (
  io::Result<()>,
  io::Result<()>,
  BufResult<usize, Vec<u8>>,
  BufResult<usize, Vec<u8>>,
  io::Result<DirectResource>,
);

pub(crate) struct Exchange {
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
    ticket: Ticket<UdpChainOut>,
    deadline: Option<Instant>,
  },
  UdpRetry {
    socket: DirectResource,
    ticket: Ticket<BufResult<usize, Vec<u8>>>,
    deadline: Option<Instant>,
  },
  TcpChain {
    ticket: Ticket<TcpChainOut>,
    timer: Io<ops::Sleep>,
  },
  TcpSend {
    socket: DirectResource,
    send: Io<ops::Send<Vec<u8>>>,
    timer: Io<ops::Sleep>,
  },
  TcpRecv {
    socket: DirectResource,
    recv: Io<ops::Recv<Vec<u8>>>,
    got: Vec<u8>,
    timer: Io<ops::Sleep>,
  },
  Finished,
}

enum Advance {
  Next(State),
  Wait(State),
  Done(Result<Message, Error>),
}

impl Exchange {
  pub(crate) fn new(
    server: SocketAddr,
    query: Query,
    timeout: Duration,
  ) -> Result<Self, Error> {
    let mut message = Message::query();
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

  fn start_udp(&self, cx: &mut Cx<'_>) -> State {
    let server = self.server;
    let bytes = self.bytes.clone();
    let timeout = self.timeout;
    let deadline = Instant::now().checked_add(timeout);
    let ticket = cx
      .chain()
      .socket(domain(server), SockType::DGRAM, SockProto::UDP, |sock, c| {
        c.connect(&sock, server)
          .send(&sock, bytes, None)
          .recv(&sock, Vec::with_capacity(UDP_RECV), None)
          .timeout(timeout)
          .keep(sock)
      })
      .submit();
    State::UdpChain { ticket, deadline }
  }

  fn retry_udp(
    &self,
    socket: DirectResource,
    mut buf: Vec<u8>,
    deadline: Option<Instant>,
    cx: &mut Cx<'_>,
  ) -> Advance {
    let Some(remaining) = remaining_timeout(deadline, self.timeout) else {
      return Advance::Done(Err(Error::Timeout));
    };
    buf.clear();
    let ticket =
      cx.chain().recv(&socket, buf, None).timeout(remaining).submit();
    Advance::Next(State::UdpRetry { socket, ticket, deadline })
  }

  fn handle_udp_datagram(
    &self,
    len: usize,
    buf: Vec<u8>,
    socket: DirectResource,
    deadline: Option<Instant>,
    cx: &mut Cx<'_>,
  ) -> Advance {
    let Some(message) = buf
      .get(..len)
      .and_then(|datagram| Message::from_vec(datagram).ok())
      .filter(|message| self.answers(message))
    else {
      return self.retry_udp(socket, buf, deadline, cx);
    };
    if !message.metadata.truncation {
      return Advance::Done(Ok(message));
    }
    self.start_tcp(cx)
  }

  fn start_tcp(&self, cx: &mut Cx<'_>) -> Advance {
    let Ok(len) = u16::try_from(self.bytes.len()) else {
      return Advance::Done(Err(Error::Io(io::Error::new(
        io::ErrorKind::InvalidInput,
        "query longer than a DNS message can be",
      ))));
    };
    let mut framed = Vec::with_capacity(2 + self.bytes.len());
    framed.extend_from_slice(&len.to_be_bytes());
    framed.extend_from_slice(&self.bytes);
    let server = self.server;
    let ticket = cx
      .chain()
      .socket(domain(server), SockType::STREAM, SockProto::TCP, |sock, c| {
        c.connect(&sock, server)
          .send(&sock, framed, None)
          .recv(&sock, Vec::with_capacity(TCP_RECV), None)
          .keep(sock)
      })
      .submit();
    Advance::Next(State::TcpChain { ticket, timer: api::sleep(self.timeout) })
  }

  fn advance_udp_chain(
    &self,
    mut ticket: Ticket<UdpChainOut>,
    deadline: Option<Instant>,
    cx: &mut Cx<'_>,
  ) -> Advance {
    let Step::Done((sock_res, conn_res, (send_res, _), (recv_res, buf), kept)) =
      ticket.poll(cx)
    else {
      return Advance::Wait(State::UdpChain { ticket, deadline });
    };
    if let Err(err) = sock_res.and(conn_res).and(send_res.map(|_| ())) {
      return Advance::Done(Err(Error::Io(err)));
    }
    match recv_res {
      Ok(len) => match kept {
        Ok(socket) => self.handle_udp_datagram(len, buf, socket, deadline, cx),
        Err(err) => Advance::Done(Err(Error::Io(err))),
      },
      Err(err) => Advance::Done(Err(map_recv_error(err))),
    }
  }

  fn advance_udp_retry(
    &self,
    socket: DirectResource,
    mut ticket: Ticket<BufResult<usize, Vec<u8>>>,
    deadline: Option<Instant>,
    cx: &mut Cx<'_>,
  ) -> Advance {
    let Step::Done((recv_res, buf)) = ticket.poll(cx) else {
      return Advance::Wait(State::UdpRetry { socket, ticket, deadline });
    };
    match recv_res {
      Ok(len) => self.handle_udp_datagram(len, buf, socket, deadline, cx),
      Err(err) => Advance::Done(Err(map_recv_error(err))),
    }
  }

  fn advance_tcp_chain(
    &self,
    mut ticket: Ticket<TcpChainOut>,
    timer: Io<ops::Sleep>,
    cx: &mut Cx<'_>,
  ) -> Advance {
    let Step::Done((
      sock_res,
      conn_res,
      (send_res, mut rest),
      (recv_res, buf),
      kept,
    )) = ticket.poll(cx)
    else {
      return poll_tcp_timer(timer, cx, |timer| State::TcpChain {
        ticket,
        timer,
      });
    };
    if let Err(err) = sock_res.and(conn_res) {
      return Advance::Done(Err(Error::Io(err)));
    }
    let socket = match kept {
      Ok(socket) => socket,
      Err(err) => return Advance::Done(Err(Error::Io(err))),
    };
    match send_res {
      Ok(0) => Advance::Done(Err(Error::Io(io::ErrorKind::WriteZero.into()))),
      Ok(sent) if sent < rest.len() => {
        rest.drain(..sent);
        let send = api::send(&socket, rest, None);
        Advance::Next(State::TcpSend { socket, send, timer })
      }
      Ok(_) => self.handle_tcp_recv(socket, recv_res, buf, Vec::new(), timer),
      Err(err) => Advance::Done(Err(Error::Io(err))),
    }
  }

  fn advance_tcp_send(
    &self,
    socket: DirectResource,
    mut send: Io<ops::Send<Vec<u8>>>,
    timer: Io<ops::Sleep>,
    cx: &mut Cx<'_>,
  ) -> Advance {
    let Step::Done((send_res, rest)) = send.poll(cx) else {
      return poll_tcp_timer(timer, cx, |timer| State::TcpSend {
        socket,
        send,
        timer,
      });
    };
    handle_tcp_send(socket, send_res, rest, timer)
  }

  fn advance_tcp_recv(
    &self,
    socket: DirectResource,
    mut recv: Io<ops::Recv<Vec<u8>>>,
    got: Vec<u8>,
    timer: Io<ops::Sleep>,
    cx: &mut Cx<'_>,
  ) -> Advance {
    let Step::Done((result, buf)) = recv.poll(cx) else {
      return poll_tcp_timer(timer, cx, |timer| State::TcpRecv {
        socket,
        recv,
        got,
        timer,
      });
    };
    self.handle_tcp_recv(socket, result, buf, got, timer)
  }

  fn handle_tcp_recv(
    &self,
    socket: DirectResource,
    result: io::Result<usize>,
    mut buf: Vec<u8>,
    mut got: Vec<u8>,
    timer: Io<ops::Sleep>,
  ) -> Advance {
    let len = match result {
      Ok(0) => {
        return Advance::Done(Err(Error::Io(
          io::ErrorKind::UnexpectedEof.into(),
        )));
      }
      Ok(len) => len,
      Err(err) => return Advance::Done(Err(Error::Io(err))),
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
      let recv = api::recv(&socket, buf, None);
      return Advance::Next(State::TcpRecv { socket, recv, got, timer });
    };
    match Message::from_vec(framed) {
      Ok(message) if self.answers(&message) => Advance::Done(Ok(message)),
      Ok(_) => {
        Advance::Done(Err(invalid_data("the answer is to another query")))
      }
      Err(err) => Advance::Done(Err(invalid_data(err.to_string()))),
    }
  }

  fn advance(&mut self, state: State, cx: &mut Cx<'_>) -> Advance {
    match state {
      State::Start => Advance::Next(self.start_udp(cx)),
      State::UdpChain { ticket, deadline } => {
        self.advance_udp_chain(ticket, deadline, cx)
      }
      State::UdpRetry { socket, ticket, deadline } => {
        self.advance_udp_retry(socket, ticket, deadline, cx)
      }
      State::TcpChain { ticket, timer } => {
        self.advance_tcp_chain(ticket, timer, cx)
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

  fn poll(&mut self, cx: &mut Cx<'_>) -> Step<Self::Item> {
    loop {
      let state = mem::replace(&mut self.state, State::Finished);
      match self.advance(state, cx) {
        Advance::Next(next) => self.state = next,
        Advance::Wait(waiting) => {
          self.state = waiting;
          return Step::Pending;
        }
        Advance::Done(result) => return Step::Done(result),
      }
    }
  }
}

fn handle_tcp_send(
  socket: DirectResource,
  send_res: io::Result<usize>,
  mut rest: Vec<u8>,
  timer: Io<ops::Sleep>,
) -> Advance {
  match send_res {
    Ok(0) => Advance::Done(Err(Error::Io(io::ErrorKind::WriteZero.into()))),
    Ok(sent) if sent < rest.len() => {
      rest.drain(..sent);
      let send = api::send(&socket, rest, None);
      Advance::Next(State::TcpSend { socket, send, timer })
    }
    Ok(_) => {
      let recv = api::recv(&socket, Vec::with_capacity(TCP_RECV), None);
      Advance::Next(State::TcpRecv { socket, recv, got: Vec::new(), timer })
    }
    Err(err) => Advance::Done(Err(Error::Io(err))),
  }
}

fn poll_tcp_timer(
  mut timer: Io<ops::Sleep>,
  cx: &mut Cx<'_>,
  rebuild: impl FnOnce(Io<ops::Sleep>) -> State,
) -> Advance {
  match timer.poll(cx) {
    Step::Pending => Advance::Wait(rebuild(timer)),
    Step::Done(Ok(())) => Advance::Done(Err(Error::Timeout)),
    Step::Done(Err(err)) => Advance::Done(Err(Error::Io(err))),
  }
}

fn remaining_timeout(
  deadline: Option<Instant>,
  fallback: Duration,
) -> Option<Duration> {
  match deadline {
    Some(deadline) => {
      deadline.checked_duration_since(Instant::now()).filter(|d| !d.is_zero())
    }
    None => Some(fallback),
  }
}

fn map_recv_error(err: io::Error) -> Error {
  if err.kind() == io::ErrorKind::TimedOut {
    Error::Timeout
  } else {
    Error::Io(err)
  }
}

fn domain(server: SocketAddr) -> SockDomain {
  match server {
    SocketAddr::V4(_) => SockDomain::IPV4,
    SocketAddr::V6(_) => SockDomain::IPV6,
  }
}

fn invalid_data(msg: impl Into<String>) -> Error {
  Error::Io(io::Error::new(io::ErrorKind::InvalidData, msg.into()))
}
