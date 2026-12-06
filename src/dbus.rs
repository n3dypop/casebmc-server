//! A small D-Bus client over a unix socket: method calls and the signals
//! that answer them, with the value types systemd and logind use. Enough to
//! talk to systemd natively instead of running `systemctl`.
//!
//! The wire format is the D-Bus specification's: a fixed header, the header
//! fields (`a(yv)`), then the body, each value aligned to its size. Messages
//! are written little-endian and read in either byte order. Authentication
//! is `EXTERNAL` (the kernel tells the peer who we are); unix file
//! descriptors are not used.

use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

/// A value read from a message.
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Byte(u8),
    Bool(bool),
    I16(i16),
    U16(u16),
    I32(i32),
    U32(u32),
    I64(i64),
    U64(u64),
    Double(f64),
    /// A string, an object path or a signature.
    Str(String),
    /// An array, a struct or a dict entry.
    List(Vec<Value>),
    Variant(Box<Value>),
}

impl Value {
    pub fn str(&self) -> &str {
        match self {
            Value::Str(s) => s,
            Value::Variant(v) => v.str(),
            _ => "",
        }
    }

    pub fn list(&self) -> &[Value] {
        match self {
            Value::List(v) => v,
            Value::Variant(v) => v.list(),
            _ => &[],
        }
    }
}

/// A value to send. The signature follows from it.
#[derive(Debug, Clone, Copy)]
pub enum Arg<'a> {
    Bool(bool),
    Str(&'a str),
    Strs(&'a [&'a str]),
}

impl Arg<'_> {
    fn signature(&self) -> &'static str {
        match self {
            Arg::Bool(_) => "b",
            Arg::Str(_) => "s",
            Arg::Strs(_) => "as",
        }
    }
}

/// A method call that failed: the error's name and its message.
#[derive(Debug, Clone, PartialEq)]
pub struct Error {
    pub name: String,
    pub message: String,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        if self.message.is_empty() {
            write!(f, "{}", self.name)
        } else {
            write!(f, "{}", self.message)
        }
    }
}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Error {
        let message = match e.kind() {
            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => "no answer in time".to_string(),
            _ => e.to_string(),
        };
        Error { name: "io".into(), message }
    }
}

fn bad(what: &str) -> Error {
    Error { name: "io".into(), message: format!("a malformed D-Bus message ({})", what) }
}

/// A signal: its member's name and its body.
#[derive(Debug, Clone, PartialEq)]
pub struct Signal {
    pub member: String,
    pub body: Vec<Value>,
}

/// The largest message read; systemd's and logind's answers are far
/// smaller.
const MAX_MESSAGE: usize = 16 << 20;
const METHOD_CALL: u8 = 1;
const METHOD_RETURN: u8 = 2;
const ERROR: u8 = 3;
const SIGNAL: u8 = 4;

pub struct Connection {
    sock: UnixStream,
    serial: u32,
    /// Signals with these members are kept for [`Connection::signal`];
    /// others are dropped.
    wanted: Vec<&'static str>,
    signals: std::collections::VecDeque<Signal>,
}

impl Connection {
    /// Connects to `path` and authenticates. `bus`: a message bus (the
    /// system bus), which wants `Hello` first; otherwise a direct
    /// connection to a service (systemd's private socket).
    pub fn open(path: &Path, bus: bool, timeout: Option<Duration>) -> Result<Connection, Error> {
        let mut sock = UnixStream::connect(path)?;
        sock.set_read_timeout(timeout)?;
        sock.set_write_timeout(Some(Duration::from_secs(10)))?;
        // SAFETY: geteuid cannot fail.
        let uid = unsafe { libc::geteuid() }.to_string();
        let hex: String = uid.bytes().map(|b| format!("{:02x}", b)).collect();
        // BEGIN goes with AUTH (as sd-bus sends it): the first message then
        // comes after the peer took BEGIN. Sent after the OK, it can reach
        // systemd together with the message, which then waits unread.
        sock.write_all(format!("\0AUTH EXTERNAL {}\r\nBEGIN\r\n", hex).as_bytes())?;
        let mut line = Vec::new();
        let mut b = [0u8; 1];
        while !line.ends_with(b"\r\n") {
            if line.len() > 512 || sock.read(&mut b)? == 0 {
                return Err(bad("authentication"));
            }
            line.push(b[0]);
        }
        if !line.starts_with(b"OK ") {
            return Err(Error { name: "auth".into(), message: format!("refused: {}", String::from_utf8_lossy(&line).trim()) });
        }
        let mut c = Connection { sock, serial: 0, wanted: Vec::new(), signals: Default::default() };
        if bus {
            c.call("org.freedesktop.DBus", "/org/freedesktop/DBus", "org.freedesktop.DBus", "Hello", &[])?;
        }
        Ok(c)
    }

    /// Keeps signals named `member` from now on, for [`Connection::signal`].
    pub fn keep_signals(&mut self, member: &'static str) {
        self.wanted.push(member);
    }

    /// Calls a method and returns the values of its answer.
    pub fn call(&mut self, dest: &str, path: &str, iface: &str, member: &str, args: &[Arg]) -> Result<Vec<Value>, Error> {
        let serial = self.send(dest, path, iface, member, args)?;
        loop {
            let m = self.read()?;
            match m.kind {
                METHOD_RETURN if m.reply_to == Some(serial) => return Ok(m.body),
                ERROR if m.reply_to == Some(serial) => {
                    let message = m.body.first().map(|v| v.str().to_string()).unwrap_or_default();
                    return Err(Error { name: m.error, message });
                }
                SIGNAL if self.wanted.contains(&m.member.as_str()) => self.signals.push_back(Signal { member: m.member, body: m.body }),
                _ => {}
            }
        }
    }

    /// The next kept signal (see [`Connection::keep_signals`]).
    pub fn signal(&mut self) -> Result<Signal, Error> {
        loop {
            if let Some(s) = self.signals.pop_front() {
                return Ok(s);
            }
            let m = self.read()?;
            if m.kind == SIGNAL && self.wanted.contains(&m.member.as_str()) {
                return Ok(Signal { member: m.member, body: m.body });
            }
        }
    }

    /// Sets how long a read may wait (`None`: as long as it takes).
    pub fn set_timeout(&self, timeout: Option<Duration>) -> Result<(), Error> {
        Ok(self.sock.set_read_timeout(timeout)?)
    }

    fn send(&mut self, dest: &str, path: &str, iface: &str, member: &str, args: &[Arg]) -> Result<u32, Error> {
        self.serial = self.serial.wrapping_add(1).max(1);
        let mut body = Writer::default();
        let mut sig = String::new();
        for a in args {
            body.arg(a);
            sig.push_str(a.signature());
        }
        let mut h = Writer::default();
        h.0.extend_from_slice(&[b'l', METHOD_CALL, 0, 1]);
        h.u32(body.0.len() as u32);
        h.u32(self.serial);
        let len_at = h.0.len();
        h.u32(0);
        let start = h.0.len();
        for (code, t, v) in [(1u8, "o", path), (2, "s", iface), (3, "s", member), (6, "s", dest), (8, "g", sig.as_str())] {
            if t == "g" && v.is_empty() {
                continue;
            }
            h.align(8);
            h.0.push(code);
            h.signature(t);
            if t == "g" {
                h.signature(v);
            } else {
                h.str(v);
            }
        }
        let len = (h.0.len() - start) as u32;
        h.0[len_at..len_at + 4].copy_from_slice(&len.to_le_bytes());
        h.align(8);
        h.0.extend_from_slice(&body.0);
        self.sock.write_all(&h.0)?;
        Ok(self.serial)
    }

    fn read(&mut self) -> Result<Message, Error> {
        let mut fixed = [0u8; 16];
        self.sock.read_exact(&mut fixed)?;
        let big = match fixed[0] {
            b'l' => false,
            b'B' => true,
            _ => return Err(bad("byte order")),
        };
        let u32_at = |i: usize| {
            let b = [fixed[i], fixed[i + 1], fixed[i + 2], fixed[i + 3]];
            (if big { u32::from_be_bytes(b) } else { u32::from_le_bytes(b) }) as usize
        };
        let (body_len, fields_len) = (u32_at(4), u32_at(12));
        // Each length alone is checked first: no sum can wrap (32-bit usize).
        if body_len > MAX_MESSAGE || fields_len > MAX_MESSAGE {
            return Err(bad("too long"));
        }
        let header_len = (16 + fields_len).next_multiple_of(8);
        if header_len + body_len > MAX_MESSAGE {
            return Err(bad("too long"));
        }
        let mut data = fixed.to_vec();
        data.resize(header_len + body_len, 0);
        self.sock.read_exact(&mut data[16..])?;
        let mut r = Reader { data: &data, pos: 12, big };
        let mut m = Message { kind: fixed[1], reply_to: None, member: String::new(), error: String::new(), body: Vec::new() };
        let mut signature = String::new();
        for field in r.value(&mut "a(yv)".chars().peekable(), 0)?.list() {
            let f = field.list();
            let (Some(Value::Byte(code)), Some(v)) = (f.first(), f.get(1)) else { continue };
            match (code, v) {
                (3, v) => m.member = v.str().to_string(),
                (4, v) => m.error = v.str().to_string(),
                (5, Value::Variant(v)) => m.reply_to = if let Value::U32(s) = **v { Some(s) } else { None },
                (8, v) => signature = v.str().to_string(),
                _ => {}
            }
        }
        r.pos = header_len;
        let mut sig = signature.chars().peekable();
        while sig.peek().is_some() {
            m.body.push(r.value(&mut sig, 0)?);
        }
        Ok(m)
    }
}

struct Message {
    kind: u8,
    reply_to: Option<u32>,
    member: String,
    error: String,
    body: Vec<Value>,
}

#[derive(Default)]
struct Writer(Vec<u8>);

impl Writer {
    fn align(&mut self, n: usize) {
        while !self.0.len().is_multiple_of(n) {
            self.0.push(0);
        }
    }

    fn u32(&mut self, v: u32) {
        self.align(4);
        self.0.extend_from_slice(&v.to_le_bytes());
    }

    fn str(&mut self, s: &str) {
        self.u32(s.len() as u32);
        self.0.extend_from_slice(s.as_bytes());
        self.0.push(0);
    }

    fn signature(&mut self, s: &str) {
        self.0.push(s.len() as u8);
        self.0.extend_from_slice(s.as_bytes());
        self.0.push(0);
    }

    fn arg(&mut self, a: &Arg) {
        match a {
            Arg::Bool(b) => self.u32(*b as u32),
            Arg::Str(s) => self.str(s),
            Arg::Strs(list) => {
                self.u32(0);
                let len_at = self.0.len() - 4;
                let start = self.0.len();
                for s in *list {
                    self.str(s);
                }
                let len = (self.0.len() - start) as u32;
                self.0[len_at..len_at + 4].copy_from_slice(&len.to_le_bytes());
            }
        }
    }
}

struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
    big: bool,
}

type Sig<'s> = std::iter::Peekable<std::str::Chars<'s>>;

impl Reader<'_> {
    fn take(&mut self, n: usize, align: usize) -> Result<&[u8], Error> {
        self.pos = self.pos.next_multiple_of(align);
        let end = self.pos.checked_add(n).ok_or_else(|| bad("too short"))?;
        let b = self.data.get(self.pos..end).ok_or_else(|| bad("too short"))?;
        self.pos += n;
        Ok(b)
    }

    fn uint(&mut self, n: usize) -> Result<u64, Error> {
        let big = self.big;
        let b = self.take(n, n)?;
        Ok(b.iter().enumerate().fold(0u64, |v, (i, x)| v | (*x as u64) << (8 * if big { n - 1 - i } else { i })))
    }

    fn text(&mut self, len: usize) -> Result<String, Error> {
        let b = self.take(len.checked_add(1).ok_or_else(|| bad("too short"))?, 1)?;
        String::from_utf8(b[..len].to_vec()).map_err(|_| bad("not UTF-8"))
    }

    /// Reads one complete type of `sig`.
    fn value(&mut self, sig: &mut Sig, depth: u32) -> Result<Value, Error> {
        if depth > 64 {
            return Err(bad("nested too deep"));
        }
        let t = sig.next().ok_or_else(|| bad("signature"))?;
        Ok(match t {
            'y' => Value::Byte(self.uint(1)? as u8),
            'b' => Value::Bool(self.uint(4)? != 0),
            'n' => Value::I16(self.uint(2)? as i16),
            'q' => Value::U16(self.uint(2)? as u16),
            'i' => Value::I32(self.uint(4)? as i32),
            'u' | 'h' => Value::U32(self.uint(4)? as u32),
            'x' => Value::I64(self.uint(8)? as i64),
            't' => Value::U64(self.uint(8)?),
            'd' => Value::Double(f64::from_bits(self.uint(8)?)),
            's' | 'o' => {
                let len = self.uint(4)? as usize;
                Value::Str(self.text(len)?)
            }
            'g' => {
                let len = self.uint(1)? as usize;
                Value::Str(self.text(len)?)
            }
            'v' => {
                let len = self.uint(1)? as usize;
                let inner = self.text(len)?;
                let mut s = inner.chars().peekable();
                let v = self.value(&mut s, depth + 1)?;
                if s.next().is_some() {
                    return Err(bad("variant"));
                }
                Value::Variant(Box::new(v))
            }
            'a' => {
                let len = self.uint(4)? as usize;
                let element: String = element_of(sig)?;
                self.pos = self.pos.next_multiple_of(alignment(element.chars().next().unwrap_or('y')));
                let end = self.pos.saturating_add(len);
                if end > self.data.len() {
                    return Err(bad("array"));
                }
                let mut items = Vec::new();
                while self.pos < end {
                    items.push(self.value(&mut element.chars().peekable(), depth + 1)?);
                }
                Value::List(items)
            }
            '(' | '{' => {
                self.pos = self.pos.next_multiple_of(8);
                let close = if t == '(' { ')' } else { '}' };
                let mut items = Vec::new();
                while sig.peek() != Some(&close) {
                    items.push(self.value(sig, depth + 1)?);
                }
                sig.next();
                Value::List(items)
            }
            _ => return Err(bad("type")),
        })
    }
}

/// Takes the next complete type from `sig` (an array's element).
fn element_of(sig: &mut Sig) -> Result<String, Error> {
    let mut out = String::new();
    let mut open = 0i32;
    loop {
        let c = sig.next().ok_or_else(|| bad("signature"))?;
        out.push(c);
        match c {
            '(' | '{' => open += 1,
            ')' | '}' => open -= 1,
            'a' => continue,
            _ => {}
        }
        if open == 0 {
            return Ok(out);
        }
    }
}

fn alignment(t: char) -> usize {
    match t {
        'y' | 'g' | 'v' => 1,
        'n' | 'q' => 2,
        'x' | 't' | 'd' | '(' | '{' => 8,
        _ => 4,
    }
}

/// The object path part for `name` (a unit's name), escaped as systemd
/// does: every byte but a-z, A-Z (and 0-9 after the first) as `_xx`.
pub fn path_label(name: &str) -> String {
    if name.is_empty() {
        return "_".into();
    }
    name.bytes()
        .enumerate()
        .map(
            |(i, b)| if b.is_ascii_alphabetic() || (i > 0 && b.is_ascii_digit()) { (b as char).to_string() } else { format!("_{:02x}", b) },
        )
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_are_escaped_like_systemd() {
        assert_eq!(path_label("rex.socket"), "rex_2esocket");
        assert_eq!(path_label("casebmc-server-stack@x1.service"), "casebmc_2dserver_2dstack_40x1_2eservice");
        assert_eq!(path_label("1a"), "_31a");
        assert_eq!(path_label(""), "_");
    }

    #[test]
    fn values_are_read_as_written() {
        // `a(usssoo)` (ListJobs) followed by a variant `s`, little-endian.
        let mut w = Writer::default();
        w.u32(0);
        w.align(8);
        let start = w.0.len();
        w.u32(7);
        for s in ["a.service", "start", "running", "/j/7", "/u/a"] {
            w.str(s);
        }
        let len = (w.0.len() - start) as u32;
        w.0[0..4].copy_from_slice(&len.to_le_bytes());
        w.signature("s");
        w.str("active");
        let mut r = Reader { data: &w.0, pos: 0, big: false };
        let mut sig = "a(usssoo)v".chars().peekable();
        let jobs = r.value(&mut sig, 0).unwrap();
        let job = &jobs.list()[0];
        assert_eq!(job.list()[0], Value::U32(7));
        assert_eq!(job.list()[1].str(), "a.service");
        assert_eq!(job.list()[5].str(), "/u/a");
        assert_eq!(r.value(&mut sig, 0).unwrap().str(), "active");
        // Big-endian numbers.
        let mut r = Reader { data: &[0, 0, 1, 2], pos: 0, big: true };
        assert_eq!(r.value(&mut "u".chars().peekable(), 0).unwrap(), Value::U32(258));
        // A short message is an error, not a panic.
        let mut r = Reader { data: &[9, 0, 0, 0, b'a'], pos: 0, big: false };
        assert!(r.value(&mut "s".chars().peekable(), 0).is_err());
    }

    #[test]
    fn calls_are_written_as_the_specification_says() {
        let mut w = Writer::default();
        w.arg(&Arg::Str("a"));
        w.arg(&Arg::Bool(true));
        w.arg(&Arg::Strs(&["x", "yz"]));
        let mut r = Reader { data: &w.0, pos: 0, big: false };
        let mut sig = "sbas".chars().peekable();
        assert_eq!(r.value(&mut sig, 0).unwrap().str(), "a");
        assert_eq!(r.value(&mut sig, 0).unwrap(), Value::Bool(true));
        let list = r.value(&mut sig, 0).unwrap();
        assert_eq!(list.list().iter().map(Value::str).collect::<Vec<_>>(), ["x", "yz"]);
    }
}
