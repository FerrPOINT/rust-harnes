//! Shared test fixtures: an in-process loopback HTTP/1.1 server (the same
//! style as the dsh-mcp `tests/common` fixture) with per-route static answers,
//! redirects, delays, and abrupt closes, plus the golden `tool/result` row
//! loader over the committed rust-harnes fixtures.
#![allow(dead_code)]

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader as TokioBufReader};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

use dsh_protocol::events::{SessionEventKind, ToolResultData};
use dsh_protocol::session::{SessionRecord, parse_session_record};

pub fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

/// The repository's golden fixtures directory.
pub fn fixtures_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures")
        .canonicalize()
        .expect("fixtures directory must exist")
}

/// One routed answer of the fixture.
#[derive(Debug, Clone)]
pub enum Answer {
    /// A complete response with an optional content type and per-route delay.
    Static {
        /// HTTP status code.
        status: u16,
        /// `Content-Type` header value (absent when `None`).
        content_type: Option<String>,
        /// Response body.
        body: Vec<u8>,
        /// Extra response headers.
        headers: Vec<(String, String)>,
        /// Delay before responding (timeout tests).
        delay: Option<Duration>,
    },
    /// A redirect status with a `Location` header.
    Redirect {
        /// HTTP status code (301/302/303/307/308).
        status: u16,
        /// The `Location` header value.
        location: String,
    },
    /// Accept the request, then close the connection without a response
    /// (transport-interruption tests).
    CloseConnection,
    /// Pick the answer by the JSON body's `query` field (multi-query search
    /// merge tests); an unmatched query answers 500.
    ByQuery(Vec<(String, Box<Answer>)>),
}

impl Answer {
    /// A static text answer with a content type.
    pub fn text(status: u16, content_type: &str, body: &str) -> Self {
        Self::Static {
            status,
            content_type: Some(content_type.to_string()),
            body: body.as_bytes().to_vec(),
            headers: Vec::new(),
            delay: None,
        }
    }

    /// A static JSON answer.
    pub fn json(status: u16, body: Value) -> Self {
        Self::Static {
            status,
            content_type: Some("application/json".to_string()),
            body: body.to_string().into_bytes(),
            headers: Vec::new(),
            delay: None,
        }
    }
}

/// One route of the fixture server.
#[derive(Debug, Clone)]
pub struct Route {
    /// HTTP method (`GET` / `POST`).
    pub method: &'static str,
    /// Exact request path (without query string).
    pub path: &'static str,
    /// The routed answer.
    pub answer: Answer,
}

/// One request the fixture observed.
#[derive(Debug, Clone)]
pub struct RecordedRequest {
    /// HTTP method.
    pub method: String,
    /// Request path with the query string.
    pub path: String,
    /// Lower-cased header name/value pairs.
    pub headers: Vec<(String, String)>,
    /// Request body.
    pub body: Vec<u8>,
}

impl RecordedRequest {
    /// One header value by lower-cased name.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(header, _)| header == name)
            .map(|(_, value)| value.as_str())
    }

    /// The parsed JSON body (panics on non-JSON — tests control the fixture).
    pub fn json(&self) -> Value {
        serde_json::from_slice(&self.body).expect("recorded body is JSON")
    }
}

/// A running loopback fixture and the requests it observed.
pub struct HttpFixture {
    /// The origin (`http://127.0.0.1:<port>`), without a trailing slash.
    pub origin: String,
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
    join: JoinHandle<()>,
}

impl HttpFixture {
    /// Every observed request, in arrival order.
    pub fn requests(&self) -> Vec<RecordedRequest> {
        lock(&self.requests).clone()
    }

    /// How often `path` was requested.
    pub fn hit_count(&self, path: &str) -> usize {
        lock(&self.requests)
            .iter()
            .filter(|request| request.path.split('?').next() == Some(path))
            .count()
    }

    /// The first observed request to `path`.
    pub fn request_to(&self, path: &str) -> Option<RecordedRequest> {
        lock(&self.requests)
            .iter()
            .find(|request| request.path.split('?').next() == Some(path))
            .cloned()
    }

    /// Stop the fixture.
    pub async fn close(self) {
        self.join.abort();
    }
}

/// Start the fixture on a loopback port.
pub async fn start_fixture(routes: Vec<Route>) -> HttpFixture {
    let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("bind fixture");
    let port = match listener.local_addr().expect("fixture address") {
        SocketAddr::V4(address) => address.port(),
        SocketAddr::V6(address) => address.port(),
    };
    let requests: Arc<Mutex<Vec<RecordedRequest>>> = Arc::new(Mutex::new(Vec::new()));
    let join = {
        let requests = Arc::clone(&requests);
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let requests = Arc::clone(&requests);
                let routes = routes.clone();
                tokio::spawn(async move {
                    let _ = serve_connection(stream, &routes, &requests).await;
                });
            }
        })
    };
    HttpFixture {
        origin: format!("http://127.0.0.1:{port}"),
        requests,
        join,
    }
}

/// One request–response exchange; the connection closes afterwards.
async fn serve_connection(
    mut stream: tokio::net::TcpStream,
    routes: &[Route],
    requests: &Mutex<Vec<RecordedRequest>>,
) -> std::io::Result<()> {
    let (reader, mut writer) = stream.split();
    let mut reader = TokioBufReader::new(reader);
    let mut request_line = String::new();
    reader.read_line(&mut request_line).await?;
    let mut content_length = 0usize;
    let mut headers = Vec::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).await? == 0 {
            return Ok(());
        }
        let line = line.trim_end_matches(['\r', '\n']);
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            let name = name.trim().to_ascii_lowercase();
            let value = value.trim().to_string();
            if name == "content-length" {
                content_length = value.parse().unwrap_or(0);
            }
            headers.push((name, value));
        }
    }
    let mut body = vec![0u8; content_length];
    reader.read_exact(&mut body).await?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let path = parts.next().unwrap_or("").to_string();
    let query_field = serde_json::from_slice::<Value>(&body)
        .ok()
        .and_then(|value| {
            value
                .get("query")
                .and_then(Value::as_str)
                .map(str::to_string)
        });
    lock(requests).push(RecordedRequest {
        method: method.clone(),
        path: path.clone(),
        headers,
        body,
    });
    let path_only = path.split('?').next().unwrap_or("");
    let route = routes
        .iter()
        .find(|route| route.method == method && route.path == path_only);
    let Some(route) = route else {
        write_response(
            &mut writer,
            404,
            Some("text/plain"),
            &[],
            b"fixture: no such route",
        )
        .await?;
        return Ok(());
    };
    let answer = match &route.answer {
        Answer::ByQuery(candidates) => {
            let query = query_field.unwrap_or_default();
            candidates
                .iter()
                .find(|(candidate, _)| *candidate == query)
                .map(|(_, answer)| answer.as_ref())
                .unwrap_or(&Answer::CloseConnection)
        }
        answer => answer,
    };
    match answer {
        Answer::Static {
            status,
            content_type,
            body,
            headers,
            delay,
        } => {
            if let Some(delay) = delay {
                tokio::time::sleep(*delay).await;
            }
            write_response(&mut writer, *status, content_type.as_deref(), headers, body).await?;
        }
        Answer::Redirect { status, location } => {
            let headers = vec![("location".to_string(), location.clone())];
            write_response(&mut writer, *status, None, &headers, &[]).await?;
        }
        Answer::CloseConnection => {
            // Drop the stream without a response: the client's established
            // connection breaks mid-exchange.
        }
        Answer::ByQuery(_) => {
            // Resolved before dispatch; an unresolved one is a fixture bug,
            // answered loudly rather than hanging the client.
            write_response(
                &mut writer,
                500,
                Some("text/plain"),
                &[],
                b"fixture: ByQuery",
            )
            .await?;
        }
    }
    Ok(())
}

/// Frame and write one response; the connection closes afterwards.
async fn write_response(
    writer: &mut tokio::net::tcp::WriteHalf<'_>,
    status: u16,
    content_type: Option<&str>,
    headers: &[(String, String)],
    body: &[u8],
) -> std::io::Result<()> {
    let reason = match status {
        200 => "OK",
        201 => "Created",
        301 => "Moved Permanently",
        302 => "Found",
        303 => "See Other",
        307 => "Temporary Redirect",
        308 => "Permanent Redirect",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        500 => "Internal Server Error",
        _ => "Status",
    };
    let mut head = format!("HTTP/1.1 {status} {reason}\r\nconnection: close\r\n");
    if let Some(content_type) = content_type {
        head.push_str(&format!("content-type: {content_type}\r\n"));
    }
    for (name, value) in headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str(&format!("content-length: {}\r\n\r\n", body.len()));
    writer.write_all(head.as_bytes()).await?;
    writer.write_all(body).await?;
    writer.flush().await
}

// ---- golden tool/result rows ----

/// The `tool/result` payload of the fixture row answering `call_id`, with
/// every `(search, replace)` substitution applied to the raw row text first
/// (endpoint URLs, workspace roots).
pub fn golden_tool_result(
    fixture: &str,
    call_id: &str,
    substitutions: &[(&str, &str)],
) -> ToolResultData {
    let path = fixtures_root().join(fixture);
    let text = std::fs::read_to_string(&path).expect("fixture file is readable");
    let (index, line) = text
        .lines()
        .enumerate()
        .find(|(_, line)| line.contains("\"tool/result\"") && line.contains(call_id))
        .unwrap_or_else(|| panic!("{}: no tool/result row for {call_id}", path.display()));
    let mut row = line.to_string();
    for (search, replace) in substitutions {
        row = row.replace(search, replace);
    }
    let mut value: Value = serde_json::from_str(&row).expect("fixture line is valid JSON");
    let object = value.as_object_mut().expect("a row is an object");
    object
        .entry("seq")
        .or_insert_with(|| Value::from(index as u64));
    object.entry("time").or_insert_with(|| Value::from(0));
    let normalized = serde_json::to_string(&value).expect("normalized row serializes");
    let record = parse_session_record(&normalized)
        .unwrap_or_else(|error| panic!("{}: failed to parse: {error}", path.display()));
    match record {
        SessionRecord::Event(event) => match event.kind {
            SessionEventKind::ToolResult(data) => data,
            other => panic!("{}: expected tool/result, got {other:?}", path.display()),
        },
        other => panic!("{}: expected an event row, got {other:?}", path.display()),
    }
}
