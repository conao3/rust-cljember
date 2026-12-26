use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Read};
use std::io::{BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpStream};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Maximum byte-string payload accepted from a Bencode peer (64 MiB).
pub const MAX_BENCODE_STRING_LEN: usize = 64 * 1024 * 1024;
/// Maximum ASCII digits/characters in an integer or byte-string length prefix.
pub const MAX_BENCODE_TOKEN_LEN: usize = 32;
/// Maximum nested list/dictionary depth accepted by the Bencode decoder.
pub const MAX_BENCODE_DEPTH: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Value {
    Int(i64),
    Bytes(Vec<u8>),
    List(Vec<Value>),
    Dict(BTreeMap<String, Value>),
}

impl Value {
    pub fn str_val(s: impl Into<String>) -> Self {
        Self::Bytes(s.into().into_bytes())
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::Bytes(b) => std::str::from_utf8(b).ok(),
            _ => None,
        }
    }

    pub fn as_list(&self) -> Option<&[Value]> {
        match self {
            Self::List(xs) => Some(xs),
            _ => None,
        }
    }

    pub fn as_dict(&self) -> Option<&BTreeMap<String, Value>> {
        match self {
            Self::Dict(m) => Some(m),
            _ => None,
        }
    }

    pub fn get_str(&self, key: &str) -> Option<&str> {
        self.as_dict()?.get(key)?.as_str()
    }

    pub fn encode(&self, out: &mut Vec<u8>) {
        match self {
            Self::Int(n) => {
                out.push(b'i');
                out.extend_from_slice(n.to_string().as_bytes());
                out.push(b'e');
            }
            Self::Bytes(b) => {
                out.extend_from_slice(b.len().to_string().as_bytes());
                out.push(b':');
                out.extend_from_slice(b);
            }
            Self::List(items) => {
                out.push(b'l');
                for item in items {
                    item.encode(out);
                }
                out.push(b'e');
            }
            Self::Dict(map) => {
                out.push(b'd');
                for (k, v) in map {
                    out.extend_from_slice(k.len().to_string().as_bytes());
                    out.push(b':');
                    out.extend_from_slice(k.as_bytes());
                    v.encode(out);
                }
                out.push(b'e');
            }
        }
    }
}

struct DecodeError {
    msg: String,
    timed_out: bool,
}

fn is_timeout_io(e: &std::io::Error) -> bool {
    matches!(
        e.kind(),
        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
    )
}

pub fn decode_from_reader<R: BufRead>(r: &mut R) -> Result<Value, String> {
    decode_from_reader_inner(r, 0).map_err(|e| e.msg)
}

fn decode_from_reader_inner<R: BufRead>(r: &mut R, depth: usize) -> Result<Value, DecodeError> {
    let mut prefix = [0u8; 1];
    r.read_exact(&mut prefix).map_err(|e| DecodeError {
        timed_out: is_timeout_io(&e),
        msg: format!("bencode read error: {e}"),
    })?;
    decode_with_first(prefix[0], r, depth)
}

fn read_until_bounded<R: BufRead>(
    r: &mut R,
    delim: u8,
    max_len: usize,
    buf: &mut Vec<u8>,
    what: &str,
) -> Result<(), DecodeError> {
    let mut byte = [0u8; 1];
    for _ in 0..=max_len {
        r.read_exact(&mut byte).map_err(|e| DecodeError {
            timed_out: is_timeout_io(&e),
            msg: format!("bencode {what} read error: {e}"),
        })?;
        if byte[0] == delim {
            return Ok(());
        }
        buf.push(byte[0]);
    }
    Err(DecodeError {
        timed_out: false,
        msg: format!("bencode {what} token exceeds {max_len} bytes"),
    })
}

fn decode_with_first<R: BufRead>(first: u8, r: &mut R, depth: usize) -> Result<Value, DecodeError> {
    match first {
        b'i' => {
            let mut buf = Vec::new();
            read_until_bounded(r, b'e', MAX_BENCODE_TOKEN_LEN, &mut buf, "int")?;
            let s = std::str::from_utf8(&buf).map_err(|e| DecodeError {
                timed_out: false,
                msg: format!("invalid utf8 in int: {e}"),
            })?;
            let n = s.parse::<i64>().map_err(|e| DecodeError {
                timed_out: false,
                msg: format!("invalid bencode int '{s}': {e}"),
            })?;
            Ok(Value::Int(n))
        }
        b'l' => {
            if depth >= MAX_BENCODE_DEPTH {
                return Err(DecodeError {
                    timed_out: false,
                    msg: format!("bencode nesting depth exceeds limit ({MAX_BENCODE_DEPTH})"),
                });
            }
            let mut items = Vec::new();
            loop {
                let mut b = [0u8; 1];
                r.read_exact(&mut b).map_err(|e| DecodeError {
                    timed_out: is_timeout_io(&e),
                    msg: format!("bencode list read error: {e}"),
                })?;
                if b[0] == b'e' {
                    break;
                }
                items.push(decode_with_first(b[0], r, depth + 1)?);
            }
            Ok(Value::List(items))
        }
        b'd' => {
            if depth >= MAX_BENCODE_DEPTH {
                return Err(DecodeError {
                    timed_out: false,
                    msg: format!("bencode nesting depth exceeds limit ({MAX_BENCODE_DEPTH})"),
                });
            }
            let mut map = BTreeMap::new();
            loop {
                let mut b = [0u8; 1];
                r.read_exact(&mut b).map_err(|e| DecodeError {
                    timed_out: is_timeout_io(&e),
                    msg: format!("bencode dict read error: {e}"),
                })?;
                if b[0] == b'e' {
                    break;
                }
                let key_val = decode_with_first(b[0], r, depth + 1)?;
                let key = match key_val {
                    Value::Bytes(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
                    _ => {
                        return Err(DecodeError {
                            timed_out: false,
                            msg: "bencode dict key must be bytes".to_string(),
                        });
                    }
                };
                let val = decode_from_reader_inner(r, depth + 1)?;
                map.insert(key, val);
            }
            Ok(Value::Dict(map))
        }
        b'0'..=b'9' => {
            let mut len_buf = vec![first];
            read_until_bounded(
                r,
                b':',
                MAX_BENCODE_TOKEN_LEN,
                &mut len_buf,
                "byte-string len",
            )?;
            let len_str = std::str::from_utf8(&len_buf).map_err(|e| DecodeError {
                timed_out: false,
                msg: format!("invalid utf8 in len: {e}"),
            })?;
            let len = len_str.parse::<usize>().map_err(|e| DecodeError {
                timed_out: false,
                msg: format!("invalid bencode length '{len_str}': {e}"),
            })?;
            if len > MAX_BENCODE_STRING_LEN {
                return Err(DecodeError {
                    timed_out: false,
                    msg: format!(
                        "bencode byte-string length {len} exceeds limit ({MAX_BENCODE_STRING_LEN})"
                    ),
                });
            }
            let mut data = Vec::with_capacity(len.min(64 * 1024));
            let mut remaining = len;
            let mut chunk = [0u8; 8192];
            while remaining > 0 {
                let want = remaining.min(chunk.len());
                let n = match r.read(&mut chunk[..want]) {
                    Ok(n) => n,
                    Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(e) => {
                        return Err(DecodeError {
                            timed_out: is_timeout_io(&e),
                            msg: format!("bencode byte-string data error: {e}"),
                        });
                    }
                };
                if n == 0 {
                    return Err(DecodeError {
                        timed_out: false,
                        msg: "unexpected EOF in bencode byte-string".to_string(),
                    });
                }
                data.extend_from_slice(&chunk[..n]);
                remaining -= n;
            }
            Ok(Value::Bytes(data))
        }
        other => Err(DecodeError {
            timed_out: false,
            msg: format!("unexpected bencode prefix byte: 0x{other:02x}"),
        }),
    }
}

#[derive(Debug, Clone)]
pub struct EvalResponse {
    pub values: Vec<String>,
    pub stdout: String,
    pub stderr: String,
    pub ns: Option<String>,
    pub ex: Option<String>,
    pub root_ex: Option<String>,
    pub status: BTreeSet<String>,
    pub truncated: bool,
}

#[derive(Clone)]
enum Endpoint {
    Tcp(u16),
    Unix(PathBuf),
}

trait Socket: Read + Write + Send {
    fn read_timeout(&self) -> io::Result<Option<Duration>>;
    fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()>;
}

macro_rules! impl_socket {
    ($stream:ty) => {
        impl Socket for $stream {
            fn read_timeout(&self) -> io::Result<Option<Duration>> {
                <$stream>::read_timeout(self)
            }
            fn set_read_timeout(&self, t: Option<Duration>) -> io::Result<()> {
                <$stream>::set_read_timeout(self, t)
            }
        }
    };
}
impl_socket!(TcpStream);
impl_socket!(UnixStream);

impl Endpoint {
    fn open(&self, timeout: Duration) -> Result<Box<dyn Socket>, String> {
        let stream: Box<dyn Socket> = match self {
            Self::Tcp(port) => {
                let addr = SocketAddr::from(([127, 0, 0, 1], *port));
                let stream = TcpStream::connect_timeout(&addr, timeout)
                    .map_err(|e| format!("failed to connect to nREPL on {addr}: {e}"))?;
                stream
                    .set_write_timeout(Some(timeout))
                    .map_err(|e| e.to_string())?;
                Box::new(stream)
            }
            Self::Unix(path) => {
                let stream = UnixStream::connect(path).map_err(|e| {
                    format!("failed to connect to nREPL on {}: {e}", path.display())
                })?;
                stream
                    .set_write_timeout(Some(timeout))
                    .map_err(|e| e.to_string())?;
                Box::new(stream)
            }
        };
        stream
            .set_read_timeout(Some(timeout))
            .map_err(|e| e.to_string())?;
        Ok(stream)
    }
}

pub struct NreplClient {
    endpoint: Endpoint,
    reader: BufReader<Box<dyn Socket>>,
    session: Option<String>,
    next_id: u64,
    poisoned: bool,
    timeout: Duration,
    timed_out: bool,
}

fn send_control_on_fresh_conn(
    endpoint: &Endpoint,
    msg: BTreeMap<String, Value>,
    id: &str,
    timeout: Duration,
) -> Result<(), String> {
    let mut stream = endpoint.open(timeout)?;
    let mut buf = Vec::new();
    Value::Dict(msg).encode(&mut buf);
    stream
        .write_all(&buf)
        .map_err(|e| format!("nREPL control write error: {e}"))?;
    stream
        .flush()
        .map_err(|e| format!("nREPL control flush error: {e}"))?;
    let mut reader = BufReader::new(stream);
    while let Ok(resp) = decode_from_reader_inner(&mut reader, 0) {
        if resp.get_str("id") == Some(id) {
            break;
        }
    }
    Ok(())
}

impl NreplClient {
    pub fn connect(port: u16, timeout: Duration) -> Result<Self, String> {
        Self::open(Endpoint::Tcp(port), timeout)
    }

    pub fn connect_unix(path: impl AsRef<Path>, timeout: Duration) -> Result<Self, String> {
        Self::open(Endpoint::Unix(path.as_ref().to_owned()), timeout)
    }

    pub(crate) fn connect_session(
        port: u16,
        socket: Option<&Path>,
        timeout: Duration,
    ) -> Result<Self, String> {
        match socket {
            Some(path) => Self::connect_unix(path, timeout),
            None => Self::connect(port, timeout),
        }
    }

    fn open(endpoint: Endpoint, timeout: Duration) -> Result<Self, String> {
        let stream = endpoint.open(timeout)?;
        Ok(Self {
            endpoint,
            reader: BufReader::new(stream),
            session: None,
            next_id: 1,
            poisoned: false,
            timeout,
            timed_out: false,
        })
    }

    /// Whether the last failed `eval` hit the read timeout (the evaluation was then interrupted).
    pub fn timed_out(&self) -> bool {
        self.timed_out
    }

    /// Read timeout this client was connected with.
    pub fn timeout(&self) -> Duration {
        self.timeout
    }

    /// Replace a poisoned connection with a fresh one to the same endpoint (new nREPL session).
    pub fn reconnect(&mut self) -> Result<(), String> {
        *self = Self::open(self.endpoint.clone(), self.timeout)?;
        Ok(())
    }

    /// Adjust the per-read socket timeout (e.g. for a long batched eval).
    pub fn set_read_timeout(&mut self, timeout: Duration) -> Result<(), String> {
        self.reader
            .get_ref()
            .set_read_timeout(Some(timeout))
            .map_err(|e| format!("failed to set read timeout: {e}"))
    }

    fn alloc_id(&mut self) -> String {
        let id = format!("cljember-{}", self.next_id);
        self.next_id += 1;
        id
    }

    fn send(&mut self, msg: BTreeMap<String, Value>) -> Result<(), String> {
        let mut buf = Vec::new();
        Value::Dict(msg).encode(&mut buf);
        if let Err(e) = self
            .reader
            .get_mut()
            .write_all(&buf)
            .and_then(|()| self.reader.get_mut().flush())
        {
            self.poisoned = true;
            return Err(format!("nREPL write error: {e}"));
        }
        Ok(())
    }

    pub fn describe(&mut self) -> Result<Value, String> {
        if self.poisoned {
            return Err("nREPL socket poisoned by prior error".to_string());
        }
        let id = self.alloc_id();
        let mut msg = BTreeMap::new();
        msg.insert("op".to_string(), Value::str_val("describe"));
        msg.insert("id".to_string(), Value::str_val(id.clone()));
        self.send(msg)?;
        loop {
            let resp = match decode_from_reader_inner(&mut self.reader, 0) {
                Ok(r) => r,
                Err(e) => {
                    self.poisoned = true;
                    return Err(e.msg);
                }
            };
            if resp.get_str("id") == Some(id.as_str()) {
                return Ok(resp);
            }
        }
    }

    pub fn clone_session(&mut self) -> Result<String, String> {
        if self.poisoned {
            return Err("nREPL socket poisoned by prior error".to_string());
        }
        let id = self.alloc_id();
        let mut msg = BTreeMap::new();
        msg.insert("op".to_string(), Value::str_val("clone"));
        msg.insert("id".to_string(), Value::str_val(id.clone()));
        self.send(msg)?;
        loop {
            let resp = match decode_from_reader_inner(&mut self.reader, 0) {
                Ok(r) => r,
                Err(e) => {
                    self.poisoned = true;
                    return Err(e.msg);
                }
            };
            if resp.get_str("id") == Some(id.as_str()) {
                if let Some(new_sess) = resp.get_str("new-session") {
                    let s = new_sess.to_string();
                    self.session = Some(s.clone());
                    return Ok(s);
                }
                return Err("nREPL clone response missing new-session".to_string());
            }
        }
    }

    pub fn interrupt(&mut self, interrupt_id: &str) -> Result<(), String> {
        let Some(sess) = self.session.clone() else {
            return Ok(());
        };
        let id = self.alloc_id();
        let mut msg = BTreeMap::new();
        msg.insert("op".to_string(), Value::str_val("interrupt"));
        msg.insert("id".to_string(), Value::str_val(id.clone()));
        msg.insert("session".to_string(), Value::str_val(sess));
        msg.insert("interrupt-id".to_string(), Value::str_val(interrupt_id));
        send_control_on_fresh_conn(&self.endpoint, msg, &id, Duration::from_secs(2))
    }

    pub fn close_session(&mut self) -> Result<(), String> {
        let Some(sess) = self.session.take() else {
            return Ok(());
        };
        let id = self.alloc_id();
        let mut msg = BTreeMap::new();
        msg.insert("op".to_string(), Value::str_val("close"));
        msg.insert("id".to_string(), Value::str_val(id.clone()));
        msg.insert("session".to_string(), Value::str_val(sess));
        if self.poisoned {
            return send_control_on_fresh_conn(&self.endpoint, msg, &id, Duration::from_secs(1));
        }
        self.send(msg)?;
        let prev_timeout = self.reader.get_ref().read_timeout().ok().flatten();
        let _ = self
            .reader
            .get_ref()
            .set_read_timeout(Some(Duration::from_secs(1)));
        while let Ok(resp) = decode_from_reader_inner(&mut self.reader, 0) {
            if resp.get_str("id") == Some(id.as_str()) {
                break;
            }
        }
        let _ = self.reader.get_ref().set_read_timeout(prev_timeout);
        Ok(())
    }

    pub fn eval(
        &mut self,
        code: &str,
        ns: Option<&str>,
        max_bytes: usize,
    ) -> Result<EvalResponse, String> {
        if self.poisoned {
            return Err("nREPL socket poisoned by prior error".to_string());
        }
        self.timed_out = false;
        if self.session.is_none() {
            self.clone_session()?;
        }
        let id = self.alloc_id();
        let mut msg = BTreeMap::new();
        msg.insert("op".to_string(), Value::str_val("eval"));
        msg.insert("id".to_string(), Value::str_val(id.clone()));
        msg.insert("code".to_string(), Value::str_val(code));
        if let Some(sess) = &self.session {
            msg.insert("session".to_string(), Value::str_val(sess.clone()));
        }
        if let Some(n) = ns {
            msg.insert("ns".to_string(), Value::str_val(n));
        }
        self.send(msg)?;

        let mut values = Vec::new();
        let mut stdout = String::new();
        let mut stderr = String::new();
        let mut out_ns = None;
        let mut ex = None;
        let mut root_ex = None;
        let mut status_set = BTreeSet::new();
        let mut truncated = false;

        loop {
            let resp = match decode_from_reader_inner(&mut self.reader, 0) {
                Ok(r) => r,
                Err(err) => {
                    self.poisoned = true;
                    if err.timed_out {
                        let _ = self.interrupt(&id);
                        self.timed_out = true;
                    }
                    return Err(err.msg);
                }
            };
            if resp.get_str("id") != Some(id.as_str()) {
                continue;
            }
            if let Some(v) = resp.get_str("value") {
                let used: usize = values.iter().map(|s: &String| s.len()).sum();
                if used >= max_bytes {
                    truncated = true;
                } else {
                    let remaining = max_bytes - used;
                    if v.len() <= remaining {
                        values.push(v.to_string());
                    } else {
                        let mut end = remaining;
                        while end > 0 && !v.is_char_boundary(end) {
                            end -= 1;
                        }
                        if end > 0 {
                            values.push(v[..end].to_string());
                        }
                        truncated = true;
                    }
                }
            }
            if let Some(out) = resp.get_str("out") {
                append_bounded(&mut stdout, out, max_bytes, &mut truncated);
            }
            if let Some(err) = resp.get_str("err") {
                append_bounded(&mut stderr, err, max_bytes, &mut truncated);
            }
            if let Some(n) = resp.get_str("ns") {
                out_ns = Some(n.to_string());
            }
            if let Some(e) = resp.get_str("ex") {
                ex = Some(e.to_string());
            }
            if let Some(re) = resp.get_str("root-ex") {
                root_ex = Some(re.to_string());
            }
            if let Some(status) = resp
                .as_dict()
                .and_then(|d| d.get("status"))
                .and_then(Value::as_list)
            {
                for s in status.iter().filter_map(Value::as_str) {
                    status_set.insert(s.to_string());
                }
                if status.iter().any(|s| {
                    matches!(
                        s.as_str(),
                        Some("done") | Some("session-closed") | Some("unknown-session")
                    )
                }) {
                    break;
                }
            }
        }

        Ok(EvalResponse {
            values,
            stdout,
            stderr,
            ns: out_ns,
            ex,
            root_ex,
            status: status_set,
            truncated,
        })
    }
}

impl Drop for NreplClient {
    fn drop(&mut self) {
        let _ = self.close_session();
    }
}

fn append_bounded(dst: &mut String, src: &str, max_bytes: usize, truncated: &mut bool) {
    if dst.len() >= max_bytes {
        *truncated = true;
        return;
    }
    let remaining = max_bytes - dst.len();
    if src.len() <= remaining {
        dst.push_str(src);
    } else {
        let mut end = remaining;
        while end > 0 && !src.is_char_boundary(end) {
            end -= 1;
        }
        dst.push_str(&src[..end]);
        *truncated = true;
    }
}
