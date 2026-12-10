//! WebSocket transport (RFC 6455) — a server-side extension without a TS
//! counterpart: the TS SDK server speaks newline-delimited stdio only.
//!
//! One WebSocket text message carries exactly one JSON-RPC frame (the same
//! payload a stdio line carries); fragmentation is reassembled before
//! dispatch. The server is single-client: connections that fail the opening
//! handshake are rejected and the listener keeps waiting; once one client is
//! served and its connection ends, the server shuts down (stdio EOF parity)
//! and the listener returns.

use std::io;
use std::sync::Arc;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use sha1::{Digest, Sha1};
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Mutex;

use crate::server::SdkServer;
use crate::transport::JsonRpcPeer;

/// The RFC 6455 opening-handshake GUID.
const WS_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
/// Largest accepted header block (the opening handshake is small).
const MAX_HEADER_BYTES: usize = 16 * 1024;
/// Largest accepted message payload (JSON-RPC frames are small; this bounds
/// a hostile peer, not legitimate traffic).
const MAX_PAYLOAD_BYTES: u64 = 64 * 1024 * 1024;

const OPCODE_CONTINUATION: u8 = 0x0;
const OPCODE_TEXT: u8 = 0x1;
const OPCODE_BINARY: u8 = 0x2;
const OPCODE_CLOSE: u8 = 0x8;
const OPCODE_PING: u8 = 0x9;
const OPCODE_PONG: u8 = 0xA;

/// One WebSocket transport failure.
#[derive(Debug, Error)]
pub enum WebSocketError {
    /// Socket I/O failure.
    #[error("websocket: {0}")]
    Io(#[from] io::Error),
    /// The opening handshake was not a valid RFC 6455 upgrade request.
    #[error("websocket handshake failed: {0}")]
    Handshake(String),
    /// The peer violated the framing protocol (a close frame was sent).
    #[error("websocket protocol violation: {0}")]
    Protocol(String),
}

/// Serve one WebSocket client on `listener` and return after it ends.
///
/// Connections that fail the opening handshake get a `400` response and the
/// listener keeps waiting. Once one client completes the handshake, it is
/// served exclusively; when its connection ends (close frame, EOF, or a
/// `shutdown` request), the server shuts down and this call returns.
pub async fn serve_websocket(
    server: &SdkServer,
    listener: TcpListener,
) -> Result<(), WebSocketError> {
    loop {
        let (stream, _peer) = listener.accept().await?;
        match handshake(stream).await {
            Ok(stream) => return serve_connection(server, stream).await,
            Err(error) => {
                tracing::warn!("websocket handshake rejected: {error}");
            }
        }
    }
}

/// Read and validate the opening handshake; on failure respond `400` and
/// report the reason.
async fn handshake(mut stream: TcpStream) -> Result<TcpStream, WebSocketError> {
    let result = read_handshake(&mut stream).await;
    match result {
        Ok(key) => {
            let accept = accept_key(&key);
            let response = format!(
                "HTTP/1.1 101 Switching Protocols\r\n\
                 Upgrade: websocket\r\n\
                 Connection: Upgrade\r\n\
                 Sec-WebSocket-Accept: {accept}\r\n\
                 \r\n"
            );
            stream.write_all(response.as_bytes()).await?;
            stream.flush().await?;
            Ok(stream)
        }
        Err(error) => {
            let _ = stream
                .write_all(b"HTTP/1.1 400 Bad Request\r\nConnection: close\r\n\r\n")
                .await;
            Err(error)
        }
    }
}

/// Read the request head byte-by-byte (no over-read into the frame stream)
/// and return the `Sec-WebSocket-Key`.
async fn read_handshake(stream: &mut TcpStream) -> Result<String, WebSocketError> {
    let mut head = Vec::with_capacity(512);
    loop {
        let byte = stream.read_u8().await.map_err(|error| {
            if error.kind() == io::ErrorKind::UnexpectedEof {
                WebSocketError::Handshake("connection closed during the handshake".to_string())
            } else {
                WebSocketError::Io(error)
            }
        })?;
        head.push(byte);
        if head.ends_with(b"\r\n\r\n") {
            break;
        }
        if head.len() > MAX_HEADER_BYTES {
            return Err(WebSocketError::Handshake(
                "header block exceeds 16 KiB".to_string(),
            ));
        }
    }
    let head = String::from_utf8_lossy(&head).into_owned();
    let mut lines = head.split("\r\n");
    let request_line = lines.next().unwrap_or_default();
    if !request_line.starts_with("GET ") || !request_line.ends_with(" HTTP/1.1") {
        return Err(WebSocketError::Handshake(format!(
            "expected a GET HTTP/1.1 request line, got {request_line:?}"
        )));
    }
    let mut upgrade = false;
    let mut connection_upgrade = false;
    let mut key: Option<String> = None;
    let mut version_ok = false;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim();
        if name.eq_ignore_ascii_case("upgrade") {
            upgrade = value.eq_ignore_ascii_case("websocket");
        } else if name.eq_ignore_ascii_case("connection") {
            connection_upgrade = value
                .split(',')
                .any(|token| token.trim().eq_ignore_ascii_case("upgrade"));
        } else if name.eq_ignore_ascii_case("sec-websocket-key") {
            key = Some(value.to_string());
        } else if name.eq_ignore_ascii_case("sec-websocket-version") {
            version_ok = value.trim() == "13";
        }
    }
    if !upgrade {
        return Err(WebSocketError::Handshake(
            "missing Upgrade: websocket".to_string(),
        ));
    }
    if !connection_upgrade {
        return Err(WebSocketError::Handshake(
            "missing Connection: upgrade".to_string(),
        ));
    }
    if !version_ok {
        return Err(WebSocketError::Handshake(
            "expected Sec-WebSocket-Version: 13".to_string(),
        ));
    }
    key.filter(|key| !key.is_empty())
        .ok_or_else(|| WebSocketError::Handshake("missing Sec-WebSocket-Key".to_string()))
}

fn accept_key(key: &str) -> String {
    let mut hasher = Sha1::new();
    hasher.update(key.as_bytes());
    hasher.update(WS_GUID.as_bytes());
    BASE64.encode(hasher.finalize())
}

struct Frame {
    fin: bool,
    opcode: u8,
    payload: Vec<u8>,
}

/// Read one frame; a clean disconnect reports `UnexpectedEof`.
async fn read_frame<R: AsyncRead + Unpin>(reader: &mut R) -> Result<Frame, WebSocketError> {
    let first = reader.read_u8().await?;
    let second = reader.read_u8().await?;
    let fin = first & 0x80 != 0;
    if first & 0x70 != 0 {
        return Err(WebSocketError::Protocol(
            "reserved bits set without a negotiated extension".to_string(),
        ));
    }
    let opcode = first & 0x0f;
    if second & 0x80 == 0 {
        return Err(WebSocketError::Protocol(
            "client frame is not masked".to_string(),
        ));
    }
    let length = match second & 0x7f {
        126 => u64::from(reader.read_u16().await?),
        127 => {
            let length = reader.read_u64().await?;
            if length & (1 << 63) != 0 {
                return Err(WebSocketError::Protocol(
                    "invalid 64-bit payload length".to_string(),
                ));
            }
            length
        }
        length => u64::from(length),
    };
    if length > MAX_PAYLOAD_BYTES {
        return Err(WebSocketError::Protocol(format!(
            "payload length {length} exceeds the 64 MiB limit"
        )));
    }
    let control = opcode >= 0x8;
    if control && (!fin || length > 125) {
        return Err(WebSocketError::Protocol(
            "control frame is fragmented or overlong".to_string(),
        ));
    }
    let mask = reader.read_u32().await?;
    let mut payload = vec![0u8; length as usize];
    reader.read_exact(&mut payload).await?;
    let mask_bytes = mask.to_be_bytes();
    for (index, byte) in payload.iter_mut().enumerate() {
        *byte ^= mask_bytes[index % 4];
    }
    Ok(Frame {
        fin,
        opcode,
        payload,
    })
}

async fn write_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    opcode: u8,
    payload: &[u8],
) -> io::Result<()> {
    let mut header = vec![0x80 | opcode];
    match payload.len() {
        0..=125 => header.push(payload.len() as u8),
        126..=65535 => {
            header.push(126);
            header.extend_from_slice(&(payload.len() as u16).to_be_bytes());
        }
        _ => {
            header.push(127);
            header.extend_from_slice(&(payload.len() as u64).to_be_bytes());
        }
    }
    writer.write_all(&header).await?;
    writer.write_all(payload).await?;
    writer.flush().await
}

/// Serve one handshaken connection to its end.
async fn serve_connection(server: &SdkServer, stream: TcpStream) -> Result<(), WebSocketError> {
    let (mut reader, writer) = stream.into_split();
    let writer = Arc::new(Mutex::new(writer));
    let (peer, frames) = JsonRpcPeer::new(server.request_handler());
    server.attach_peer(peer.clone());
    let writer_task = tokio::spawn({
        let writer = Arc::clone(&writer);
        async move {
            let mut frames = frames;
            while let Some(frame) = frames.recv().await {
                let mut guard = writer.lock().await;
                if write_frame(&mut *guard, OPCODE_TEXT, frame.as_bytes())
                    .await
                    .is_err()
                {
                    return;
                }
            }
        }
    });
    let result = read_loop(&peer, &mut reader, &writer).await;
    peer.input_closed();
    if let Err(error) = server.shutdown().await {
        tracing::warn!("shutdown after transport end failed: {error}");
    }
    server.detach_peer(&peer);
    peer.close();
    drop(peer);
    let _ = writer_task.await;
    result
}

/// The frame loop: dispatch text messages, answer pings, echo closes.
async fn read_loop(
    peer: &JsonRpcPeer,
    reader: &mut tokio::net::tcp::OwnedReadHalf,
    writer: &Arc<Mutex<tokio::net::tcp::OwnedWriteHalf>>,
) -> Result<(), WebSocketError> {
    let mut message: Vec<u8> = Vec::new();
    loop {
        let frame = tokio::select! {
            frame = read_frame(reader) => frame,
            () = peer.closed() => return Ok(()),
        };
        let frame = match frame {
            Ok(frame) => frame,
            Err(WebSocketError::Io(error))
                if matches!(
                    error.kind(),
                    io::ErrorKind::UnexpectedEof | io::ErrorKind::ConnectionReset
                ) =>
            {
                return Ok(());
            }
            Err(error) => {
                // Protocol violations get a close frame with the fitting code.
                let code = match &error {
                    WebSocketError::Protocol(reason) if reason.contains("UTF-8") => 1007u16,
                    WebSocketError::Protocol(_) => 1002u16,
                    _ => 1002u16,
                };
                let mut guard = writer.lock().await;
                let _ = write_frame(&mut *guard, OPCODE_CLOSE, &code.to_be_bytes()).await;
                return Err(error);
            }
        };
        match frame.opcode {
            OPCODE_TEXT | OPCODE_CONTINUATION => {
                if frame.opcode == OPCODE_TEXT && !message.is_empty() {
                    let mut guard = writer.lock().await;
                    let _ = write_frame(&mut *guard, OPCODE_CLOSE, &1002u16.to_be_bytes()).await;
                    return Err(WebSocketError::Protocol(
                        "new message before the fragmented one finished".to_string(),
                    ));
                }
                message.extend_from_slice(&frame.payload);
                if message.len() as u64 > MAX_PAYLOAD_BYTES {
                    let mut guard = writer.lock().await;
                    let _ = write_frame(&mut *guard, OPCODE_CLOSE, &1009u16.to_be_bytes()).await;
                    return Err(WebSocketError::Protocol(
                        "message exceeds the 64 MiB limit".to_string(),
                    ));
                }
                if !frame.fin {
                    continue;
                }
                let text = match String::from_utf8(std::mem::take(&mut message)) {
                    Ok(text) => text,
                    Err(_) => {
                        let mut guard = writer.lock().await;
                        let _ =
                            write_frame(&mut *guard, OPCODE_CLOSE, &1007u16.to_be_bytes()).await;
                        return Err(WebSocketError::Protocol(
                            "text message is not valid UTF-8".to_string(),
                        ));
                    }
                };
                peer.process_incoming(&text);
            }
            OPCODE_BINARY => {
                let mut guard = writer.lock().await;
                let _ = write_frame(&mut *guard, OPCODE_CLOSE, &1003u16.to_be_bytes()).await;
                return Err(WebSocketError::Protocol(
                    "binary frames carry no JSON-RPC payload".to_string(),
                ));
            }
            OPCODE_PING => {
                let mut guard = writer.lock().await;
                if write_frame(&mut *guard, OPCODE_PONG, &frame.payload)
                    .await
                    .is_err()
                {
                    return Ok(());
                }
            }
            OPCODE_PONG => {}
            OPCODE_CLOSE => {
                let mut guard = writer.lock().await;
                let _ = write_frame(&mut *guard, OPCODE_CLOSE, &frame.payload).await;
                return Ok(());
            }
            unknown => {
                let mut guard = writer.lock().await;
                let _ = write_frame(&mut *guard, OPCODE_CLOSE, &1002u16.to_be_bytes()).await;
                return Err(WebSocketError::Protocol(format!(
                    "unsupported opcode {unknown}"
                )));
            }
        }
    }
}
