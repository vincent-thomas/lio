use std::{
  fmt,
  sync::atomic::{AtomicU16, Ordering},
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProtoError(String);

impl ProtoError {
  fn new(msg: impl Into<String>) -> Self {
    Self(msg.into())
  }
}

impl fmt::Display for ProtoError {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.write_str(&self.0)
  }
}

impl std::error::Error for ProtoError {}

pub mod rr {
  use std::{
    fmt,
    net::{Ipv4Addr, Ipv6Addr},
  };

  use super::ProtoError;

  pub mod rdata {
    use std::{
      fmt,
      net::{Ipv4Addr, Ipv6Addr},
    };

    use super::Name;

    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
    pub struct A(pub Ipv4Addr);

    impl fmt::Display for A {
      fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
      }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
    pub struct AAAA(pub Ipv6Addr);

    impl fmt::Display for AAAA {
      fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
      }
    }

    #[derive(Clone, Debug, PartialEq, Eq, Hash)]
    pub struct MX {
      pub preference: u16,
      pub exchange: Name,
    }

    impl MX {
      pub const fn new(preference: u16, exchange: Name) -> Self {
        Self { preference, exchange }
      }

      pub const fn preference(&self) -> u16 {
        self.preference
      }

      pub const fn exchange(&self) -> &Name {
        &self.exchange
      }
    }

    impl fmt::Display for MX {
      fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}", self.preference, self.exchange)
      }
    }

    #[derive(Clone, Debug, PartialEq, Eq, Hash)]
    pub struct SRV {
      pub priority: u16,
      pub weight: u16,
      pub port: u16,
      pub target: Name,
    }

    impl fmt::Display for SRV {
      fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
          f,
          "{} {} {} {}",
          self.priority, self.weight, self.port, self.target
        )
      }
    }
  }

  #[derive(Clone, Debug, PartialEq, Eq, Hash)]
  pub struct Name {
    labels: Vec<String>,
    fqdn: bool,
  }

  impl Name {
    pub fn from_ascii(s: &str) -> Result<Self, ProtoError> {
      if !s.is_ascii() {
        return Err(ProtoError::new("non-ASCII domain name"));
      }
      Self::parse_labels(s)
    }

    pub fn from_utf8(s: &str) -> Result<Self, ProtoError> {
      Self::from_ascii(s)
    }

    fn parse_labels(s: &str) -> Result<Self, ProtoError> {
      if s.is_empty() {
        return Err(ProtoError::new("empty domain name"));
      }
      if s == "." {
        return Ok(Self { labels: Vec::new(), fqdn: true });
      }
      let (trimmed, fqdn) =
        s.strip_suffix('.').map_or((s, false), |rest| (rest, true));
      let mut labels = Vec::new();
      let mut wire_len = 1usize;
      for label in trimmed.split('.') {
        if label.is_empty() || label.len() > 63 {
          return Err(ProtoError::new("invalid label length"));
        }
        wire_len += 1 + label.len();
        if wire_len > 255 {
          return Err(ProtoError::new("domain name exceeds 255 bytes"));
        }
        labels.push(label.to_ascii_lowercase());
      }
      Ok(Self { labels, fqdn })
    }

    pub const fn is_fqdn(&self) -> bool {
      self.fqdn
    }

    pub const fn set_fqdn(&mut self, fqdn: bool) {
      self.fqdn = fqdn;
    }

    pub fn num_labels(&self) -> u8 {
      u8::try_from(self.labels.len()).unwrap_or(u8::MAX)
    }

    pub fn append_domain(mut self, domain: &Self) -> Result<Self, ProtoError> {
      let mut wire_len = 1usize;
      for label in self.labels.iter().chain(&domain.labels) {
        wire_len += 1 + label.len();
        if wire_len > 255 {
          return Err(ProtoError::new("domain name exceeds 255 bytes"));
        }
      }
      self.labels.extend(domain.labels.iter().cloned());
      self.fqdn = domain.fqdn;
      Ok(self)
    }

    pub fn to_ascii(&self) -> String {
      if self.labels.is_empty() {
        return ".".to_owned();
      }
      let mut out = self.labels.join(".");
      if self.fqdn {
        out.push('.');
      }
      out
    }

    pub(super) fn encode(&self, buf: &mut Vec<u8>) -> Result<(), ProtoError> {
      let mut wire_len = 1usize;
      for label in &self.labels {
        let len = u8::try_from(label.len())
          .map_err(|_| ProtoError::new("label too long"))?;
        if len == 0 || len > 63 {
          return Err(ProtoError::new("invalid label length"));
        }
        wire_len += 1 + usize::from(len);
        if wire_len > 255 {
          return Err(ProtoError::new("domain name exceeds 255 bytes"));
        }
        buf.push(len);
        buf.extend_from_slice(label.as_bytes());
      }
      buf.push(0);
      Ok(())
    }

    pub(super) fn decode(
      packet: &[u8],
      offset: &mut usize,
    ) -> Result<Self, ProtoError> {
      let mut labels = Vec::new();
      let mut pos = *offset;
      let mut jumped = false;
      let mut jumps = 0u8;
      let mut wire_len = 1usize;

      loop {
        let &len = packet
          .get(pos)
          .ok_or_else(|| ProtoError::new("truncated domain name"))?;
        if len == 0 {
          if !jumped {
            *offset = pos + 1;
          }
          break;
        }
        if len & 0xC0 == 0xC0 {
          let &lo = packet
            .get(pos + 1)
            .ok_or_else(|| ProtoError::new("truncated compression pointer"))?;
          let ptr = usize::from(u16::from_be_bytes([len & 0x3F, lo]));
          if ptr >= packet.len() {
            return Err(ProtoError::new("compression pointer out of bounds"));
          }
          jumps += 1;
          if jumps > 64 {
            return Err(ProtoError::new("compression pointer loop"));
          }
          if !jumped {
            *offset = pos + 2;
            jumped = true;
          }
          pos = ptr;
          continue;
        }
        if len & 0xC0 != 0 {
          return Err(ProtoError::new("invalid label header"));
        }
        let end = pos + 1 + usize::from(len);
        let bytes = packet
          .get(pos + 1..end)
          .ok_or_else(|| ProtoError::new("truncated label"))?;
        let label = std::str::from_utf8(bytes)
          .map_err(|_| ProtoError::new("non-UTF-8 label"))?;
        wire_len += 1 + usize::from(len);
        if wire_len > 255 {
          return Err(ProtoError::new("domain name exceeds 255 bytes"));
        }
        labels.push(label.to_ascii_lowercase());
        pos = end;
      }

      Ok(Self { labels, fqdn: true })
    }
  }

  impl fmt::Display for Name {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
      f.write_str(&self.to_ascii())
    }
  }

  #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
  #[non_exhaustive]
  pub enum RecordType {
    A,
    NS,
    CNAME,
    SOA,
    PTR,
    MX,
    TXT,
    AAAA,
    SRV,
    OPT,
    Unknown(u16),
  }

  impl RecordType {
    pub const fn to_u16(self) -> u16 {
      match self {
        Self::A => 1,
        Self::NS => 2,
        Self::CNAME => 5,
        Self::SOA => 6,
        Self::PTR => 12,
        Self::MX => 15,
        Self::TXT => 16,
        Self::AAAA => 28,
        Self::SRV => 33,
        Self::OPT => 41,
        Self::Unknown(v) => v,
      }
    }

    pub const fn from_u16(v: u16) -> Self {
      match v {
        1 => Self::A,
        2 => Self::NS,
        5 => Self::CNAME,
        6 => Self::SOA,
        12 => Self::PTR,
        15 => Self::MX,
        16 => Self::TXT,
        28 => Self::AAAA,
        33 => Self::SRV,
        41 => Self::OPT,
        other => Self::Unknown(other),
      }
    }
  }

  impl fmt::Display for RecordType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
      match self {
        Self::A => f.write_str("A"),
        Self::NS => f.write_str("NS"),
        Self::CNAME => f.write_str("CNAME"),
        Self::SOA => f.write_str("SOA"),
        Self::PTR => f.write_str("PTR"),
        Self::MX => f.write_str("MX"),
        Self::TXT => f.write_str("TXT"),
        Self::AAAA => f.write_str("AAAA"),
        Self::SRV => f.write_str("SRV"),
        Self::OPT => f.write_str("OPT"),
        Self::Unknown(v) => write!(f, "TYPE{v}"),
      }
    }
  }

  #[derive(Clone, Debug, PartialEq, Eq)]
  #[non_exhaustive]
  pub enum RData {
    A(rdata::A),
    AAAA(rdata::AAAA),
    CNAME(Name),
    NS(Name),
    PTR(Name),
    MX(rdata::MX),
    TXT(Vec<Vec<u8>>),
    SRV(rdata::SRV),
    Unknown { record_type: RecordType, data: Vec<u8> },
  }

  impl RData {
    pub const fn record_type(&self) -> RecordType {
      match self {
        Self::A(_) => RecordType::A,
        Self::AAAA(_) => RecordType::AAAA,
        Self::CNAME(_) => RecordType::CNAME,
        Self::NS(_) => RecordType::NS,
        Self::PTR(_) => RecordType::PTR,
        Self::MX(_) => RecordType::MX,
        Self::TXT(_) => RecordType::TXT,
        Self::SRV(_) => RecordType::SRV,
        Self::Unknown { record_type, .. } => *record_type,
      }
    }

    pub(super) fn encode(&self, buf: &mut Vec<u8>) -> Result<(), ProtoError> {
      match self {
        Self::A(a) => buf.extend_from_slice(&a.0.octets()),
        Self::AAAA(aaaa) => buf.extend_from_slice(&aaaa.0.octets()),
        Self::CNAME(n) | Self::NS(n) | Self::PTR(n) => n.encode(buf)?,
        Self::MX(mx) => {
          buf.extend_from_slice(&mx.preference().to_be_bytes());
          mx.exchange().encode(buf)?;
        }
        Self::TXT(chunks) => {
          for chunk in chunks {
            let len = u8::try_from(chunk.len())
              .map_err(|_| ProtoError::new("TXT chunk exceeds 255 bytes"))?;
            buf.push(len);
            buf.extend_from_slice(chunk);
          }
        }
        Self::SRV(srv) => {
          buf.extend_from_slice(&srv.priority.to_be_bytes());
          buf.extend_from_slice(&srv.weight.to_be_bytes());
          buf.extend_from_slice(&srv.port.to_be_bytes());
          srv.target.encode(buf)?;
        }
        Self::Unknown { data, .. } => buf.extend_from_slice(data),
      }
      Ok(())
    }

    pub(super) fn decode(
      record_type: RecordType,
      packet: &[u8],
      start: usize,
      len: usize,
    ) -> Result<Self, ProtoError> {
      let end = start
        .checked_add(len)
        .filter(|&e| e <= packet.len())
        .ok_or_else(|| ProtoError::new("truncated rdata"))?;
      let raw = &packet[start..end];
      match record_type {
        RecordType::A => {
          let octets: [u8; 4] = raw
            .try_into()
            .map_err(|_| ProtoError::new("invalid A record length"))?;
          Ok(Self::A(rdata::A(Ipv4Addr::from(octets))))
        }
        RecordType::AAAA => {
          let octets: [u8; 16] = raw
            .try_into()
            .map_err(|_| ProtoError::new("invalid AAAA record length"))?;
          Ok(Self::AAAA(rdata::AAAA(Ipv6Addr::from(octets))))
        }
        RecordType::CNAME => {
          let mut pos = start;
          Ok(Self::CNAME(Name::decode(packet, &mut pos)?))
        }
        RecordType::NS => {
          let mut pos = start;
          Ok(Self::NS(Name::decode(packet, &mut pos)?))
        }
        RecordType::PTR => {
          let mut pos = start;
          Ok(Self::PTR(Name::decode(packet, &mut pos)?))
        }
        RecordType::MX => {
          if len < 3 {
            return Err(ProtoError::new("truncated MX record"));
          }
          let pref = u16::from_be_bytes([raw[0], raw[1]]);
          let mut pos = start + 2;
          let exchange = Name::decode(packet, &mut pos)?;
          Ok(Self::MX(rdata::MX::new(pref, exchange)))
        }
        RecordType::TXT => {
          let mut chunks = Vec::new();
          let mut pos = 0;
          while pos < raw.len() {
            let clen = usize::from(raw[pos]);
            let cend = pos + 1 + clen;
            let chunk = raw
              .get(pos + 1..cend)
              .ok_or_else(|| ProtoError::new("truncated TXT chunk"))?;
            chunks.push(chunk.to_vec());
            pos = cend;
          }
          Ok(Self::TXT(chunks))
        }
        RecordType::SRV => {
          if len < 7 {
            return Err(ProtoError::new("truncated SRV record"));
          }
          let priority = u16::from_be_bytes([raw[0], raw[1]]);
          let weight = u16::from_be_bytes([raw[2], raw[3]]);
          let port = u16::from_be_bytes([raw[4], raw[5]]);
          let mut pos = start + 6;
          let target = Name::decode(packet, &mut pos)?;
          Ok(Self::SRV(rdata::SRV { priority, weight, port, target }))
        }
        other => Ok(Self::Unknown { record_type: other, data: raw.to_vec() }),
      }
    }
  }

  impl fmt::Display for RData {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
      match self {
        Self::A(a) => a.fmt(f),
        Self::AAAA(aaaa) => aaaa.fmt(f),
        Self::CNAME(n) | Self::NS(n) | Self::PTR(n) => n.fmt(f),
        Self::MX(mx) => mx.fmt(f),
        Self::TXT(chunks) => {
          for (i, chunk) in chunks.iter().enumerate() {
            if i > 0 {
              f.write_str(" ")?;
            }
            write!(f, "\"{}\"", String::from_utf8_lossy(chunk))?;
          }
          Ok(())
        }
        Self::SRV(srv) => srv.fmt(f),
        Self::Unknown { record_type, data } => {
          write!(f, "{record_type} ({} bytes)", data.len())
        }
      }
    }
  }

  #[derive(Clone, Debug, PartialEq, Eq)]
  pub struct Record {
    pub name: Name,
    pub ttl: u32,
    pub data: RData,
  }

  impl Record {
    pub const fn from_rdata(name: Name, ttl: u32, data: RData) -> Self {
      Self { name, ttl, data }
    }

    pub const fn record_type(&self) -> RecordType {
      self.data.record_type()
    }
  }

  impl fmt::Display for Record {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
      write!(
        f,
        "{} {} IN {} {}",
        self.name,
        self.ttl,
        self.record_type(),
        self.data
      )
    }
  }
}

pub mod op {
  use std::fmt;

  use super::{
    ProtoError, next_id,
    rr::{Name, RData, Record, RecordType},
  };

  const CLASS_IN: u16 = 1;

  #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
  pub enum MessageType {
    Query,
    Response,
  }

  #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
  pub enum OpCode {
    Query,
    Other(u8),
  }

  impl OpCode {
    const fn to_u8(self) -> u8 {
      match self {
        Self::Query => 0,
        Self::Other(v) => v & 0x0F,
      }
    }

    const fn from_u8(v: u8) -> Self {
      match v & 0x0F {
        0 => Self::Query,
        other => Self::Other(other),
      }
    }
  }

  #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
  #[non_exhaustive]
  pub enum ResponseCode {
    NoError,
    FormErr,
    ServFail,
    NXDomain,
    NotImp,
    Refused,
    Unknown(u16),
  }

  impl ResponseCode {
    pub const fn to_u16(self) -> u16 {
      match self {
        Self::NoError => 0,
        Self::FormErr => 1,
        Self::ServFail => 2,
        Self::NXDomain => 3,
        Self::NotImp => 4,
        Self::Refused => 5,
        Self::Unknown(v) => v,
      }
    }

    pub const fn from_u16(v: u16) -> Self {
      match v {
        0 => Self::NoError,
        1 => Self::FormErr,
        2 => Self::ServFail,
        3 => Self::NXDomain,
        4 => Self::NotImp,
        5 => Self::Refused,
        other => Self::Unknown(other),
      }
    }
  }

  impl fmt::Display for ResponseCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
      match self {
        Self::NoError => f.write_str("NoError"),
        Self::FormErr => f.write_str("FormErr"),
        Self::ServFail => f.write_str("ServFail"),
        Self::NXDomain => f.write_str("NXDomain"),
        Self::NotImp => f.write_str("NotImp"),
        Self::Refused => f.write_str("Refused"),
        Self::Unknown(v) => write!(f, "RCODE({v})"),
      }
    }
  }

  #[allow(clippy::struct_excessive_bools)]
  #[derive(Clone, Debug, PartialEq, Eq)]
  pub struct Metadata {
    pub id: u16,
    pub message_type: MessageType,
    pub op_code: OpCode,
    pub authoritative: bool,
    pub truncation: bool,
    pub recursion_desired: bool,
    pub recursion_available: bool,
    pub response_code: ResponseCode,
  }

  #[derive(Clone, Debug, PartialEq, Eq)]
  pub struct Query {
    name: Name,
    query_type: RecordType,
  }

  impl Query {
    #[allow(clippy::self_named_constructors)]
    pub const fn query(name: Name, query_type: RecordType) -> Self {
      Self { name, query_type }
    }

    pub const fn name(&self) -> &Name {
      &self.name
    }

    pub const fn query_type(&self) -> RecordType {
      self.query_type
    }
  }

  #[derive(Clone, Copy, Debug, PartialEq, Eq)]
  pub struct Edns {
    max_payload: u16,
  }

  impl Edns {
    pub const fn new() -> Self {
      Self { max_payload: 512 }
    }

    pub const fn set_max_payload(&mut self, max_payload: u16) {
      self.max_payload = max_payload;
    }

    pub const fn max_payload(&self) -> u16 {
      self.max_payload
    }
  }

  impl Default for Edns {
    fn default() -> Self {
      Self::new()
    }
  }

  #[derive(Clone, Debug, PartialEq, Eq)]
  pub struct Message {
    pub metadata: Metadata,
    pub queries: Vec<Query>,
    pub answers: Vec<Record>,
    pub name_servers: Vec<Record>,
    pub additionals: Vec<Record>,
    pub edns: Option<Edns>,
  }

  impl Message {
    pub fn query() -> Self {
      Self {
        metadata: Metadata {
          id: next_id(),
          message_type: MessageType::Query,
          op_code: OpCode::Query,
          authoritative: false,
          truncation: false,
          recursion_desired: false,
          recursion_available: false,
          response_code: ResponseCode::NoError,
        },
        queries: Vec::new(),
        answers: Vec::new(),
        name_servers: Vec::new(),
        additionals: Vec::new(),
        edns: None,
      }
    }

    pub const fn response(id: u16, op_code: OpCode) -> Self {
      Self {
        metadata: Metadata {
          id,
          message_type: MessageType::Response,
          op_code,
          authoritative: false,
          truncation: false,
          recursion_desired: false,
          recursion_available: false,
          response_code: ResponseCode::NoError,
        },
        queries: Vec::new(),
        answers: Vec::new(),
        name_servers: Vec::new(),
        additionals: Vec::new(),
        edns: None,
      }
    }

    pub fn add_query(&mut self, query: Query) {
      self.queries.push(query);
    }

    pub fn add_queries(&mut self, queries: impl IntoIterator<Item = Query>) {
      self.queries.extend(queries);
    }

    pub fn add_answers(&mut self, answers: impl IntoIterator<Item = Record>) {
      self.answers.extend(answers);
    }

    pub const fn set_edns(&mut self, edns: Edns) {
      self.edns = Some(edns);
    }

    pub fn to_vec(&self) -> Result<Vec<u8>, ProtoError> {
      let mut buf = Vec::with_capacity(64);
      let qr = u16::from(self.metadata.message_type == MessageType::Response);
      let opcode = u16::from(self.metadata.op_code.to_u8());
      let aa = u16::from(self.metadata.authoritative);
      let tc = u16::from(self.metadata.truncation);
      let rd = u16::from(self.metadata.recursion_desired);
      let ra = u16::from(self.metadata.recursion_available);
      let rcode = self.metadata.response_code.to_u16() & 0x000F;
      let flags = (qr << 15)
        | (opcode << 11)
        | (aa << 10)
        | (tc << 9)
        | (rd << 8)
        | (ra << 7)
        | rcode;

      let ar_count = self.additionals.len() + usize::from(self.edns.is_some());
      let qd = u16::try_from(self.queries.len())
        .map_err(|_| ProtoError::new("too many queries"))?;
      let an = u16::try_from(self.answers.len())
        .map_err(|_| ProtoError::new("too many answers"))?;
      let ns = u16::try_from(self.name_servers.len())
        .map_err(|_| ProtoError::new("too many authority records"))?;
      let ar = u16::try_from(ar_count)
        .map_err(|_| ProtoError::new("too many additional records"))?;

      buf.extend_from_slice(&self.metadata.id.to_be_bytes());
      buf.extend_from_slice(&flags.to_be_bytes());
      buf.extend_from_slice(&qd.to_be_bytes());
      buf.extend_from_slice(&an.to_be_bytes());
      buf.extend_from_slice(&ns.to_be_bytes());
      buf.extend_from_slice(&ar.to_be_bytes());

      for q in &self.queries {
        q.name.encode(&mut buf)?;
        buf.extend_from_slice(&q.query_type.to_u16().to_be_bytes());
        buf.extend_from_slice(&CLASS_IN.to_be_bytes());
      }
      for rec in
        self.answers.iter().chain(&self.name_servers).chain(&self.additionals)
      {
        encode_record(rec, &mut buf)?;
      }
      if let Some(edns) = self.edns {
        buf.push(0);
        buf.extend_from_slice(&RecordType::OPT.to_u16().to_be_bytes());
        buf.extend_from_slice(&edns.max_payload.to_be_bytes());
        buf.extend_from_slice(&0u32.to_be_bytes());
        buf.extend_from_slice(&0u16.to_be_bytes());
      }
      Ok(buf)
    }

    pub fn from_vec(packet: &[u8]) -> Result<Self, ProtoError> {
      if packet.len() < 12 {
        return Err(ProtoError::new("DNS message shorter than 12 bytes"));
      }
      let id = u16::from_be_bytes([packet[0], packet[1]]);
      let flags = u16::from_be_bytes([packet[2], packet[3]]);
      let qd = usize::from(u16::from_be_bytes([packet[4], packet[5]]));
      let an = usize::from(u16::from_be_bytes([packet[6], packet[7]]));
      let ns = usize::from(u16::from_be_bytes([packet[8], packet[9]]));
      let ar = usize::from(u16::from_be_bytes([packet[10], packet[11]]));

      let mut pos = 12;
      let mut queries = Vec::with_capacity(qd.min(16));
      for _ in 0..qd {
        let name = Name::decode(packet, &mut pos)?;
        let qtype = read_u16(packet, &mut pos)?;
        let _qclass = read_u16(packet, &mut pos)?;
        queries.push(Query::query(name, RecordType::from_u16(qtype)));
      }

      let answers = decode_records(packet, &mut pos, an)?;
      let name_servers = decode_records(packet, &mut pos, ns)?;
      let mut additionals = Vec::new();
      let mut edns = None;
      let mut ext_rcode = 0u16;
      for _ in 0..ar {
        let name = Name::decode(packet, &mut pos)?;
        let rtype = RecordType::from_u16(read_u16(packet, &mut pos)?);
        let class = read_u16(packet, &mut pos)?;
        let ttl = read_u32(packet, &mut pos)?;
        let rdlen = usize::from(read_u16(packet, &mut pos)?);
        if rtype == RecordType::OPT {
          ext_rcode = u16::from((ttl >> 24) as u8);
          edns = Some(Edns { max_payload: class });
          pos = pos
            .checked_add(rdlen)
            .filter(|&e| e <= packet.len())
            .ok_or_else(|| ProtoError::new("truncated OPT record"))?;
        } else {
          let data = RData::decode(rtype, packet, pos, rdlen)?;
          pos += rdlen;
          additionals.push(Record { name, ttl, data });
        }
      }

      let rcode = (ext_rcode << 4) | (flags & 0x000F);
      Ok(Self {
        metadata: Metadata {
          id,
          message_type: if flags & 0x8000 != 0 {
            MessageType::Response
          } else {
            MessageType::Query
          },
          op_code: OpCode::from_u8(((flags >> 11) & 0x0F) as u8),
          authoritative: flags & 0x0400 != 0,
          truncation: flags & 0x0200 != 0,
          recursion_desired: flags & 0x0100 != 0,
          recursion_available: flags & 0x0080 != 0,
          response_code: ResponseCode::from_u16(rcode),
        },
        queries,
        answers,
        name_servers,
        additionals,
        edns,
      })
    }
  }

  fn encode_record(rec: &Record, buf: &mut Vec<u8>) -> Result<(), ProtoError> {
    rec.name.encode(buf)?;
    buf.extend_from_slice(&rec.record_type().to_u16().to_be_bytes());
    buf.extend_from_slice(&CLASS_IN.to_be_bytes());
    buf.extend_from_slice(&rec.ttl.to_be_bytes());
    let len_pos = buf.len();
    buf.extend_from_slice(&0u16.to_be_bytes());
    rec.data.encode(buf)?;
    let rdlen = u16::try_from(buf.len() - len_pos - 2)
      .map_err(|_| ProtoError::new("rdata exceeds 65535 bytes"))?;
    buf[len_pos..len_pos + 2].copy_from_slice(&rdlen.to_be_bytes());
    Ok(())
  }

  fn decode_records(
    packet: &[u8],
    pos: &mut usize,
    count: usize,
  ) -> Result<Vec<Record>, ProtoError> {
    let mut records = Vec::with_capacity(count.min(32));
    for _ in 0..count {
      let name = Name::decode(packet, pos)?;
      let rtype = RecordType::from_u16(read_u16(packet, pos)?);
      let _class = read_u16(packet, pos)?;
      let ttl = read_u32(packet, pos)?;
      let rdlen = usize::from(read_u16(packet, pos)?);
      let data = RData::decode(rtype, packet, *pos, rdlen)?;
      *pos += rdlen;
      records.push(Record { name, ttl, data });
    }
    Ok(records)
  }

  fn read_u16(packet: &[u8], pos: &mut usize) -> Result<u16, ProtoError> {
    let bytes: [u8; 2] = packet
      .get(*pos..*pos + 2)
      .ok_or_else(|| ProtoError::new("unexpected end of DNS message"))?
      .try_into()
      .map_err(|_| ProtoError::new("unexpected end of DNS message"))?;
    *pos += 2;
    Ok(u16::from_be_bytes(bytes))
  }

  fn read_u32(packet: &[u8], pos: &mut usize) -> Result<u32, ProtoError> {
    let bytes: [u8; 4] = packet
      .get(*pos..*pos + 4)
      .ok_or_else(|| ProtoError::new("unexpected end of DNS message"))?
      .try_into()
      .map_err(|_| ProtoError::new("unexpected end of DNS message"))?;
    *pos += 4;
    Ok(u32::from_be_bytes(bytes))
  }

  #[cfg(kani)]
  mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn record_type_u16_roundtrip() {
      let v: u16 = kani::any();
      let rt = RecordType::from_u16(v);
      assert_eq!(rt.to_u16(), v);
    }

    #[kani::proof]
    fn response_code_u16_roundtrip() {
      let v: u16 = kani::any();
      let rc = ResponseCode::from_u16(v);
      if v <= 10 {
        assert_eq!(rc.to_u16(), v);
      }
    }

    #[kani::proof]
    fn opcode_u8_roundtrip() {
      let v: u8 = kani::any();
      let op = OpCode::from_u8(v);
      if v <= 2 {
        assert_eq!(op.to_u8(), v);
      }
    }

    #[kani::proof]
    fn read_u16_and_u32_no_panic() {
      let buf: [u8; 8] = kani::any();
      let len: usize = kani::any();
      let mut pos: usize = kani::any();
      kani::assume(len <= buf.len());
      kani::assume(pos <= len);
      let slice = &buf[..len];

      let start = pos;
      match read_u16(slice, &mut pos) {
        Ok(val) => {
          assert!(len - start >= 2);
          assert_eq!(pos, start + 2);
          assert_eq!(val, u16::from_be_bytes([slice[start], slice[start + 1]]));
        }
        Err(_) => {
          assert!(len - start < 2);
        }
      }

      let mut pos32: usize = kani::any();
      kani::assume(pos32 <= len);
      let start32 = pos32;
      match read_u32(slice, &mut pos32) {
        Ok(val) => {
          assert!(len - start32 >= 4);
          assert_eq!(pos32, start32 + 4);
          assert_eq!(
            val,
            u32::from_be_bytes([
              slice[start32],
              slice[start32 + 1],
              slice[start32 + 2],
              slice[start32 + 3],
            ])
          );
        }
        Err(_) => {
          assert!(len - start32 < 4);
        }
      }
    }
  }
}

static NEXT_ID: AtomicU16 = AtomicU16::new(1);

fn next_id() -> u16 {
  NEXT_ID.fetch_add(1, Ordering::Relaxed)
}

#[cfg(test)]
mod proptests {
  use super::op::{Message, MessageType, Query, ResponseCode};
  use super::rr::{Name, RData, RecordType, rdata};
  use proptest::prelude::*;
  use std::net::Ipv4Addr;

  fn encode_wire_name(labels: &[String], out: &mut Vec<u8>) {
    for label in labels {
      out.push(label.len() as u8);
      out.extend_from_slice(label.as_bytes());
    }
    out.push(0);
  }

  fn build_oracle_a_response(
    id: u16,
    labels: &[String],
    ip: Ipv4Addr,
    ttl: u32,
    use_pointer: bool,
  ) -> Vec<u8> {
    let mut pkt = Vec::new();
    pkt.extend_from_slice(&id.to_be_bytes());
    // QR=1, RD=1, RA=1, RCODE=0
    pkt.extend_from_slice(&0x8180_u16.to_be_bytes());
    // QDCOUNT=1, ANCOUNT=1, NSCOUNT=0, ARCOUNT=0
    pkt.extend_from_slice(&1_u16.to_be_bytes());
    pkt.extend_from_slice(&1_u16.to_be_bytes());
    pkt.extend_from_slice(&0_u16.to_be_bytes());
    pkt.extend_from_slice(&0_u16.to_be_bytes());
    // Question at offset 12
    encode_wire_name(labels, &mut pkt);
    pkt.extend_from_slice(&1_u16.to_be_bytes()); // TYPE A
    pkt.extend_from_slice(&1_u16.to_be_bytes()); // CLASS IN
    // Answer
    if use_pointer {
      pkt.extend_from_slice(&0xC00C_u16.to_be_bytes()); // pointer to offset 12
    } else {
      encode_wire_name(labels, &mut pkt);
    }
    pkt.extend_from_slice(&1_u16.to_be_bytes()); // TYPE A
    pkt.extend_from_slice(&1_u16.to_be_bytes()); // CLASS IN
    pkt.extend_from_slice(&ttl.to_be_bytes());
    pkt.extend_from_slice(&4_u16.to_be_bytes());
    pkt.extend_from_slice(&ip.octets());
    pkt
  }

  proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    #[test]
    fn arbitrary_bytes_never_panic_and_valid_messages_roundtrip(
      bytes in prop::collection::vec(any::<u8>(), 0..=256)
    ) {
      if let Ok(msg) = Message::from_vec(&bytes)
        && let Ok(encoded) = msg.to_vec()
      {
        let reparsed =
          Message::from_vec(&encoded).expect("re-encoded message must parse");
        prop_assert_eq!(reparsed.metadata.id, msg.metadata.id);
        prop_assert_eq!(
          reparsed.metadata.response_code,
          msg.metadata.response_code
        );
        prop_assert_eq!(reparsed.queries.len(), msg.queries.len());
        prop_assert_eq!(reparsed.answers.len(), msg.answers.len());
      }
    }

    #[test]
    fn differential_oracle_a_response(
      id in any::<u16>(),
      labels in prop::collection::vec("[a-z0-9]{1,12}", 1..=4),
      octets in any::<[u8; 4]>(),
      ttl in any::<u32>(),
      use_pointer in any::<bool>(),
    ) {
      let ip = Ipv4Addr::from(octets);
      let pkt = build_oracle_a_response(id, &labels, ip, ttl, use_pointer);
      let msg = Message::from_vec(&pkt).expect("valid RFC 1035 A response");
      prop_assert_eq!(msg.metadata.id, id);
      prop_assert_eq!(msg.metadata.message_type, MessageType::Response);
      prop_assert_eq!(msg.metadata.response_code, ResponseCode::NoError);
      prop_assert_eq!(msg.queries.len(), 1);
      prop_assert_eq!(msg.answers.len(), 1);
      prop_assert_eq!(msg.answers[0].record_type(), RecordType::A);
      prop_assert_eq!(&msg.answers[0].data, &RData::A(rdata::A(ip)));

      // Any strict prefix of a valid packet must fail to parse.
      for cut in 0..pkt.len() {
        prop_assert!(Message::from_vec(&pkt[..cut]).is_err());
      }
    }

    #[test]
    fn query_encode_decode_roundtrip(
      id in any::<u16>(),
      labels in prop::collection::vec("[a-z0-9]{1,12}", 1..=4),
      is_aaaa in any::<bool>(),
    ) {
      let fqdn = format!("{}.", labels.join("."));
      let name = Name::from_ascii(&fqdn).expect("valid ascii name");
      let rtype = if is_aaaa { RecordType::AAAA } else { RecordType::A };
      let mut msg = Message::query();
      msg.metadata.id = id;
      msg.add_query(Query::query(name, rtype));
      let wire = msg.to_vec().expect("encode query");
      let parsed = Message::from_vec(&wire).expect("decode query");
      prop_assert_eq!(parsed.metadata.id, id);
      prop_assert_eq!(parsed.queries.len(), 1);
      prop_assert_eq!(parsed.queries[0].query_type(), rtype);
    }
  }
}
