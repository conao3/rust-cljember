use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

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
    decode_from_reader_inner(r).map_err(|e| e.msg)
}

fn decode_from_reader_inner<R: BufRead>(r: &mut R) -> Result<Value, DecodeError> {
    let mut prefix = [0u8; 1];
    r.read_exact(&mut prefix).map_err(|e| DecodeError {
        timed_out: is_timeout_io(&e),
        msg: format!("bencode read error: {e}"),
    })?;
    decode_with_first(prefix[0], r).map_err(|msg| DecodeError {
        msg,
        timed_out: false,
    })
}

fn decode_with_first<R: BufRead>(first: u8, r: &mut R) -> Result<Value, String> {
    match first {
        b'i' => {
            let mut buf = Vec::new();
            r.read_until(b'e', &mut buf)
                .map_err(|e| format!("bencode int read error: {e}"))?;
            if buf.last() != Some(&b'e') {
                return Err("unterminated bencode int".to_string());
            }
            buf.pop();
            let s = std::str::from_utf8(&buf).map_err(|e| format!("invalid utf8 in int: {e}"))?;
            let n = s
                .parse::<i64>()
                .map_err(|e| format!("invalid bencode int '{s}': {e}"))?;
            Ok(Value::Int(n))
        }
        b'l' => {
            let mut items = Vec::new();
            loop {
                let mut b = [0u8; 1];
                r.read_exact(&mut b)
                    .map_err(|e| format!("bencode list read error: {e}"))?;
                if b[0] == b'e' {
                    break;
                }
                items.push(decode_with_first(b[0], r)?);
            }
            Ok(Value::List(items))
        }
        b'd' => {
            let mut map = BTreeMap::new();
            loop {
                let mut b = [0u8; 1];
                r.read_exact(&mut b)
                    .map_err(|e| format!("bencode dict read error: {e}"))?;
                if b[0] == b'e' {
                    break;
                }
                let key_val = decode_with_first(b[0], r)?;
                let key = match key_val {
                    Value::Bytes(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
                    _ => return Err("bencode dict key must be bytes".to_string()),
                };
                let val = decode_from_reader(r)?;
                map.insert(key, val);
            }
            Ok(Value::Dict(map))
        }
        b'0'..=b'9' => {
            let mut len_buf = vec![first];
            r.read_until(b':', &mut len_buf)
                .map_err(|e| format!("bencode byte-string len error: {e}"))?;
            if len_buf.last() != Some(&b':') {
                return Err("unterminated bencode byte-string length".to_string());
            }
            len_buf.pop();
            let len_str =
                std::str::from_utf8(&len_buf).map_err(|e| format!("invalid utf8 in len: {e}"))?;
            let len = len_str
                .parse::<usize>()
                .map_err(|e| format!("invalid bencode length '{len_str}': {e}"))?;
            let mut data = vec![0u8; len];
            r.read_exact(&mut data)
                .map_err(|e| format!("bencode byte-string data error: {e}"))?;
            Ok(Value::Bytes(data))
        }
        other => Err(format!("unexpected bencode prefix byte: 0x{other:02x}")),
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
    pub truncated: bool,
}

pub struct NreplClient {
    reader: BufReader<TcpStream>,
    writer: TcpStream,
    session: Option<String>,
    next_id: u64,
}

impl NreplClient {
    pub fn connect(port: u16, timeout: Duration) -> Result<Self, String> {
        let addr = SocketAddr::from(([127, 0, 0, 1], port));
        let stream = TcpStream::connect_timeout(&addr, timeout)
            .map_err(|e| format!("failed to connect to nREPL on 127.0.0.1:{port}: {e}"))?;
        stream
            .set_read_timeout(Some(timeout))
            .map_err(|e| format!("failed to set read timeout: {e}"))?;
        stream
            .set_write_timeout(Some(timeout))
            .map_err(|e| format!("failed to set write timeout: {e}"))?;
        let writer = stream
            .try_clone()
            .map_err(|e| format!("failed to clone nREPL socket: {e}"))?;
        Ok(Self {
            reader: BufReader::new(stream),
            writer,
            session: None,
            next_id: 1,
        })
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
        self.writer
            .write_all(&buf)
            .map_err(|e| format!("nREPL write error: {e}"))?;
        self.writer
            .flush()
            .map_err(|e| format!("nREPL flush error: {e}"))
    }

    pub fn describe(&mut self) -> Result<Value, String> {
        let id = self.alloc_id();
        let mut msg = BTreeMap::new();
        msg.insert("op".to_string(), Value::str_val("describe"));
        msg.insert("id".to_string(), Value::str_val(id.clone()));
        self.send(msg)?;
        loop {
            let resp = decode_from_reader(&mut self.reader)?;
            if resp.get_str("id") == Some(id.as_str()) {
                return Ok(resp);
            }
        }
    }

    pub fn clone_session(&mut self) -> Result<String, String> {
        let id = self.alloc_id();
        let mut msg = BTreeMap::new();
        msg.insert("op".to_string(), Value::str_val("clone"));
        msg.insert("id".to_string(), Value::str_val(id.clone()));
        self.send(msg)?;
        loop {
            let resp = decode_from_reader(&mut self.reader)?;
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
        self.send(msg)?;
        let prev_timeout = self.reader.get_ref().read_timeout().ok().flatten();
        let _ = self
            .reader
            .get_ref()
            .set_read_timeout(Some(Duration::from_secs(2)));
        while let Ok(resp) = decode_from_reader(&mut self.reader) {
            if resp.get_str("id") == Some(id.as_str()) {
                break;
            }
        }
        let _ = self.reader.get_ref().set_read_timeout(prev_timeout);
        Ok(())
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
        self.send(msg)?;
        let prev_timeout = self.reader.get_ref().read_timeout().ok().flatten();
        let _ = self
            .reader
            .get_ref()
            .set_read_timeout(Some(Duration::from_secs(1)));
        while let Ok(resp) = decode_from_reader(&mut self.reader) {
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
        let mut truncated = false;

        loop {
            let resp = match decode_from_reader_inner(&mut self.reader) {
                Ok(r) => r,
                Err(err) => {
                    if err.timed_out {
                        let _ = self.interrupt(&id);
                    }
                    return Err(err.msg);
                }
            };
            if resp.get_str("id") != Some(id.as_str()) {
                continue;
            }
            if let Some(v) = resp.get_str("value") {
                if values.iter().map(|s: &String| s.len()).sum::<usize>() + v.len() <= max_bytes {
                    values.push(v.to_string());
                } else {
                    truncated = true;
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
                let done = status.iter().any(|s| {
                    matches!(
                        s.as_str(),
                        Some("done") | Some("eval-error") | Some("interrupted")
                    )
                });
                if status.iter().any(|s| s.as_str() == Some("done")) {
                    break;
                }
                if done && ex.is_some() && !status.iter().any(|s| s.as_str() == Some("done")) {
                    continue;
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
