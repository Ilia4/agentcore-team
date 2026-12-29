use serde::Serialize;
use serde_json::Value;
use std::{
    io::{self, Read, Write},
    net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const HEADER_LIMIT: usize = 16 * 1024;
const BODY_LIMIT: usize = 8 * 1024 * 1024;
const RESPONSE_LIMIT: usize = 24 * 1024 * 1024;
const IO_LIMIT: Duration = Duration::from_secs(2);

#[derive(Clone, Copy)]
pub(super) struct Engine(pub SocketAddr);

impl Engine {
    pub(super) fn status(self) -> io::Result<Value> {
        self.get("/health")
    }

    pub(super) fn stats(self) -> io::Result<Value> {
        self.get("/api/stats")
    }

    pub(super) fn idle(self, model: &str) -> io::Result<bool> {
        let value = self.status()?;
        Ok(value["status"] == "ok"
            && value["model"] == model
            && value["slots"].as_u64() == Some(1)
            && value["waiting"].as_u64() == Some(0))
    }

    fn get(self, path: &str) -> io::Result<Value> {
        let mut socket = TcpStream::connect_timeout(&self.0, IO_LIMIT)?;
        socket.set_read_timeout(Some(IO_LIMIT))?;
        socket.set_write_timeout(Some(IO_LIMIT))?;
        write!(
            socket,
            "GET {path} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n",
            self.0
        )?;
        let mut bytes = Vec::new();
        socket.take(1024 * 1024).read_to_end(&mut bytes)?;
        let header = header_end(&bytes).ok_or_else(|| invalid("invalid RustingStrata response"))?;
        serde_json::from_slice(&bytes[header..]).map_err(io::Error::other)
    }
}

#[derive(Debug, Clone, Serialize)]
pub(super) struct Exchange {
    pub index: usize,
    pub tools: Vec<String>,
    pub system_bytes: usize,
    pub request_bytes: usize,
    pub forwarded_ms: u64,
    pub first_body_ms: Option<u64>,
    pub duration_ms: Option<u64>,
    pub completed: bool,
}

pub(super) struct Proxy {
    pub address: SocketAddr,
    stop: Arc<AtomicBool>,
    exchanges: Arc<Mutex<Vec<Exchange>>>,
    worker: Option<JoinHandle<()>>,
}

impl Proxy {
    pub(super) fn start(
        engine: Engine,
        token: String,
        model: String,
        tools: Vec<String>,
        limit: usize,
    ) -> io::Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let address = listener.local_addr()?;
        let stop = Arc::new(AtomicBool::new(false));
        let exchanges = Arc::new(Mutex::new(Vec::new()));
        let worker = {
            let stop = Arc::clone(&stop);
            let exchanges = Arc::clone(&exchanges);
            thread::Builder::new().name("qwen-relay".into()).spawn(move || {
                let route = Route { engine, token, model, tools, limit, stop, exchanges, started: Instant::now() };
                for stream in listener.incoming() {
                    if route.stop.load(Ordering::Acquire) {
                        break;
                    }
                    let Ok(mut stream) = stream else { break };
                    // This loop owns the only forwarded request. Other sockets wait in the accept queue.
                    if let Err(error) = route.forward(&mut stream) {
                        let _ = write!(stream, "HTTP/1.1 503 Service Unavailable\r\nConnection: close\r\nContent-Type: text/plain\r\n\r\n{error}");
                    }
                }
            })?
        };
        Ok(Self {
            address,
            stop,
            exchanges,
            worker: Some(worker),
        })
    }

    pub(super) fn snapshot(&self) -> Vec<Exchange> {
        self.exchanges.lock().expect("relay mutex").clone()
    }

    pub(super) fn close(&mut self) {
        if let Some(worker) = self.worker.take() {
            self.stop.store(true, Ordering::Release);
            let _ = TcpStream::connect_timeout(&self.address, IO_LIMIT);
            let _ = worker.join();
        }
    }
}

impl Drop for Proxy {
    fn drop(&mut self) {
        self.close();
    }
}

struct Route {
    engine: Engine,
    token: String,
    model: String,
    tools: Vec<String>,
    limit: usize,
    stop: Arc<AtomicBool>,
    exchanges: Arc<Mutex<Vec<Exchange>>>,
    started: Instant,
}

impl Route {
    fn forward(&self, downstream: &mut TcpStream) -> io::Result<()> {
        downstream.set_read_timeout(Some(IO_LIMIT))?;
        downstream.set_write_timeout(Some(IO_LIMIT))?;
        let (header, bytes) = read_header(downstream)?;
        let mut headers = [httparse::EMPTY_HEADER; 32];
        let mut request = httparse::Request::new(&mut headers);
        request.parse(&header).map_err(io::Error::other)?;
        if request.method != Some("POST") || request.path != Some("/v1/chat/completions") {
            return Err(invalid("only local chat completions are supported"));
        }
        let mut length = None;
        let mut authenticated = false;
        for field in request.headers {
            if field.name.eq_ignore_ascii_case("transfer-encoding") {
                return Err(invalid("request transfer encoding is unsupported"));
            }
            if field.name.eq_ignore_ascii_case("content-length") {
                if length.is_some() {
                    return Err(invalid("duplicate content length"));
                }
                length = std::str::from_utf8(field.value)
                    .ok()
                    .and_then(|v| v.parse::<usize>().ok());
            }
            if field.name.eq_ignore_ascii_case("authorization") {
                authenticated = field.value.strip_prefix(b"Bearer ") == Some(self.token.as_bytes());
            }
        }
        if !authenticated {
            return Err(invalid("local relay authentication failed"));
        }
        let length = length
            .filter(|n| (bytes.len()..=BODY_LIMIT).contains(n))
            .ok_or_else(|| invalid("invalid or oversized request body"))?;
        let mut body = bytes;
        let received = body.len();
        body.resize(length, 0);
        let body_start = Instant::now();
        let mut offset = received;
        while offset < length {
            if self.stop.load(Ordering::Acquire) || body_start.elapsed() >= IO_LIMIT {
                return Err(invalid("request body timed out"));
            }
            let count = downstream.read(&mut body[offset..])?;
            if count == 0 {
                return Err(invalid("incomplete request body"));
            }
            offset += count;
        }
        let (tools, system_bytes) = self.inspect(&body)?;
        let start = Instant::now();
        loop {
            if self.stop.load(Ordering::Acquire) {
                return Err(invalid("relay stopped"));
            }
            if self.engine.idle(&self.model)? {
                break;
            }
            if start.elapsed() >= Duration::from_secs(15) {
                return Err(invalid(
                    "RustingStrata is busy or did not confirm one idle slot",
                ));
            }
            thread::sleep(Duration::from_millis(200));
        }
        let index = {
            let mut list = self.exchanges.lock().expect("relay mutex");
            let index = list.len();
            if index >= self.limit {
                return Err(invalid("model request limit reached"));
            }
            list.push(Exchange {
                index: index + 1,
                tools,
                system_bytes,
                request_bytes: body.len(),
                forwarded_ms: millis(self.started.elapsed()),
                first_body_ms: None,
                duration_ms: None,
                completed: false,
            });
            index
        };
        let forwarded = Instant::now();
        let result = self.copy(downstream, &body, index, forwarded);
        let mut list = self.exchanges.lock().expect("relay mutex");
        list[index].duration_ms = Some(millis(forwarded.elapsed()));
        list[index].completed = result.is_ok();
        // The socket has been dropped here before the listener can start the next request.
        // After any forwarded response, writing an HTTP error into its body would corrupt it.
        Ok(())
    }

    fn inspect(&self, body: &[u8]) -> io::Result<(Vec<String>, usize)> {
        let value: Value = serde_json::from_slice(body).map_err(io::Error::other)?;
        if value["model"] != self.model || value["stream"] != true {
            return Err(invalid("expected configured local model and streaming"));
        }
        let mut tools = Vec::new();
        for tool in value["tools"].as_array().into_iter().flatten() {
            let name = tool["function"]["name"]
                .as_str()
                .ok_or_else(|| invalid("unknown tool"))?;
            if !self.tools.iter().any(|allowed| allowed == name) {
                return Err(invalid(
                    "OpenCode supplied a tool outside the configured profile",
                ));
            }
            tools.push(name.to_owned());
        }
        let messages = value["messages"]
            .as_array()
            .ok_or_else(|| invalid("messages required"))?;
        let mut system_bytes = 0;
        for message in messages {
            if message["content"]
                .as_array()
                .is_some_and(|parts| parts.iter().any(|part| part["type"] != "text"))
            {
                return Err(invalid("only text parts can be sent to Qwen"));
            }
            if message["role"] == "system" || message["role"] == "developer" {
                system_bytes += message["content"].as_str().map_or_else(
                    || {
                        message["content"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(|part| part["text"].as_str())
                            .map(str::len)
                            .sum()
                    },
                    str::len,
                );
            }
        }
        Ok((tools, system_bytes))
    }

    fn copy(
        &self,
        downstream: &mut TcpStream,
        body: &[u8],
        index: usize,
        start: Instant,
    ) -> io::Result<()> {
        let mut upstream = TcpStream::connect_timeout(&self.engine.0, IO_LIMIT)?;
        upstream.set_read_timeout(Some(Duration::from_millis(150)))?;
        upstream.set_write_timeout(Some(IO_LIMIT))?;
        write!(
            upstream,
            "POST /v1/chat/completions HTTP/1.1\r\nHost: {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            self.engine.0,
            body.len()
        )?;
        upstream.write_all(body)?;
        let mut buffer = [0; 8192];
        let mut total = 0;
        let mut prefix = Vec::new();
        let mut first_body = false;
        loop {
            if self.stop.load(Ordering::Acquire) {
                return Err(invalid("relay cancelled"));
            }
            match upstream.read(&mut buffer) {
                Ok(0) if first_body => return Ok(()),
                Ok(0) => return Err(invalid("engine closed before response body")),
                Ok(n) => {
                    total += n;
                    if total > RESPONSE_LIMIT {
                        return Err(invalid("engine response exceeded its byte limit"));
                    }
                    if !first_body {
                        prefix.extend_from_slice(&buffer[..n]);
                        if header_end(&prefix).is_some_and(|end| end < prefix.len()) {
                            first_body = true;
                            self.exchanges.lock().expect("relay mutex")[index].first_body_ms =
                                Some(millis(start.elapsed()));
                        } else if prefix.len() > HEADER_LIMIT {
                            return Err(invalid("oversized engine response headers"));
                        }
                    }
                    downstream.write_all(&buffer[..n])?;
                }
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) => {}
                Err(error) => return Err(error),
            }
        }
    }
}

pub(super) fn millis(duration: Duration) -> u64 {
    duration.as_millis().try_into().unwrap_or(u64::MAX)
}

fn header_end(bytes: &[u8]) -> Option<usize> {
    bytes
        .windows(4)
        .position(|part| part == b"\r\n\r\n")
        .map(|index| index + 4)
}

fn read_header(stream: &mut TcpStream) -> io::Result<(Vec<u8>, Vec<u8>)> {
    let start = Instant::now();
    let mut bytes = Vec::new();
    let mut buffer = [0; 4096];
    loop {
        let n = stream.read(&mut buffer)?;
        if n == 0 || bytes.len() + n > HEADER_LIMIT || start.elapsed() > IO_LIMIT {
            return Err(invalid("incomplete or oversized request headers"));
        }
        bytes.extend_from_slice(&buffer[..n]);
        if let Some(end) = header_end(&bytes) {
            let tail = bytes.split_off(end);
            return Ok((bytes, tail));
        }
    }
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    const KEY: &str = "test-key";
    const MODEL: &str = "qwen4-35b";

    fn request(address: SocketAddr, tools: Value) -> String {
        let mut client = TcpStream::connect(address).unwrap();
        client.set_read_timeout(Some(IO_LIMIT)).unwrap();
        let body = serde_json::json!({"model":MODEL,"stream":true,"messages":[{"role":"system","content":"test"}],"tools":tools}).to_string();
        write!(client, "POST /v1/chat/completions HTTP/1.1\r\nAuthorization: Bearer {KEY}\r\nContent-Length: {}\r\n\r\n{body}", body.len()).unwrap();
        let mut response = String::new();
        client.read_to_string(&mut response).unwrap();
        response
    }

    fn idle_reply(stream: &mut TcpStream) {
        let body = r#"{"status":"ok","model":"qwen4-35b","slots":1,"waiting":0}"#;
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
    }

    #[test]
    fn relay_serializes_two_client_requests() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let worker = thread::spawn(move || {
            for _ in 0..2 {
                let (mut probe, _) = listener.accept().unwrap();
                let (head, _) = read_header(&mut probe).unwrap();
                assert!(head.starts_with(b"GET /health"));
                idle_reply(&mut probe);
                drop(probe);
                let (mut server, _) = listener.accept().unwrap();
                assert!(
                    read_header(&mut server)
                        .unwrap()
                        .0
                        .starts_with(b"POST /v1/chat/completions")
                );
                thread::sleep(Duration::from_millis(80));
                listener.set_nonblocking(true).unwrap();
                assert_eq!(
                    listener.accept().unwrap_err().kind(),
                    io::ErrorKind::WouldBlock
                );
                listener.set_nonblocking(false).unwrap();
                server
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nOK",
                    )
                    .unwrap();
            }
        });
        let mut relay = Proxy::start(Engine(address), KEY.into(), MODEL.into(), vec![], 3).unwrap();
        let results = thread::scope(|scope| {
            let first = scope.spawn(|| request(relay.address, Value::Null));
            let second = scope.spawn(|| request(relay.address, Value::Null));
            [first.join().unwrap(), second.join().unwrap()]
        });
        worker.join().unwrap();
        relay.close();
        assert!(results.iter().all(|result| result.ends_with("OK")));
        assert_eq!(relay.snapshot().len(), 2);
    }

    #[test]
    fn cancellation_closes_upstream_and_profile_rejects_extra_tools() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let (ready, active) = mpsc::channel();
        let worker = thread::spawn(move || {
            let (mut probe, _) = listener.accept().unwrap();
            read_header(&mut probe).unwrap();
            idle_reply(&mut probe);
            drop(probe);
            let (mut server, _) = listener.accept().unwrap();
            // Read the complete POST to isolate EOF caused by relay cancellation.
            let (header, tail) = read_header(&mut server).unwrap();
            let header = String::from_utf8(header).unwrap();
            let length = header
                .lines()
                .find_map(|line| line.strip_prefix("Content-Length: "))
                .unwrap()
                .parse::<usize>()
                .unwrap();
            let mut remainder = vec![0; length - tail.len()];
            server.read_exact(&mut remainder).unwrap();
            server.set_read_timeout(Some(IO_LIMIT)).unwrap();
            ready.send(()).unwrap();
            assert_eq!(server.read(&mut [0]).unwrap(), 0);
        });
        let mut relay = Proxy::start(Engine(address), KEY.into(), MODEL.into(), vec![], 3).unwrap();
        let rejected = request(
            relay.address,
            serde_json::json!([{"function":{"name":"edit"}}]),
        );
        assert!(rejected.contains("tool outside"));
        let client_address = relay.address;
        let client = thread::spawn(move || request(client_address, Value::Null));
        active.recv_timeout(IO_LIMIT).unwrap();
        relay.close();
        worker.join().unwrap();
        client.join().unwrap();
        assert!(!relay.snapshot()[0].completed);
    }
}
