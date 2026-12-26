use dsh_protocol::message::{ContentBlock, Message};
use serde_json::json;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

use crate::BlockAssembler;

use super::*;

const KEY: &str = "direct-fixture-key";

fn config() -> LlmCallConfig {
    LlmCallConfig {
        provider: "direct".to_owned(),
        model: "fixture".to_owned(),
        reasoning_effort: None,
        temperature: None,
        max_tokens: Some(200),
        stop: None,
    }
}

async fn request(listener: &TcpListener) -> (TcpStream, Value) {
    let (connection, _) = listener.accept().await.unwrap();
    let mut buffer = BufReader::new(connection);
    let mut line = String::new();
    buffer.read_line(&mut line).await.unwrap();
    assert_eq!(line, "POST /models/v1/chat/completions HTTP/1.1\r\n");
    let mut authorization = false;
    let mut size = None;
    loop {
        line.clear();
        assert_ne!(buffer.read_line(&mut line).await.unwrap(), 0);
        if line == "\r\n" {
            break;
        }
        let (header, value) = line.split_once(':').unwrap();
        if header.eq_ignore_ascii_case("authorization") {
            assert_eq!(value.trim(), format!("Bearer {KEY}"));
            authorization = true;
        }
        if header.eq_ignore_ascii_case("content-length") {
            size = Some(value.trim().parse::<usize>().unwrap());
        }
    }
    assert!(authorization);
    let mut body = vec![0; size.unwrap()];
    buffer.read_exact(&mut body).await.unwrap();
    let request = serde_json::from_slice(&body).unwrap();
    (buffer.into_inner(), request)
}

async fn sse_headers(socket: &mut TcpStream) {
    socket
        .write_all(
            b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
        )
        .await
        .unwrap();
}

async fn event(socket: &mut TcpStream, delta: Value, finish: Option<&str>) {
    let frame = json!({"object":"chat.completion.chunk","choices":[{"index":0,"delta":delta,"finish_reason":finish}]});
    socket
        .write_all(format!("data: {frame}\r\n\r\n").as_bytes())
        .await
        .unwrap();
}

#[test]
fn direct_configuration_requires_a_dedicated_https_route_and_key() {
    for url in [
        "http://example.test/v1",
        "https://user@example.test/v1",
        "https://fleet-managed-model.invalid/v1",
        "https://example.test/v1?redirect=invalid",
    ] {
        assert_eq!(
            ChatCompletionsProvider::new("direct", "fixture", url, KEY)
                .err()
                .unwrap()
                .code(),
            codes::INVALID_CONFIG
        );
    }
    assert_eq!(
        ChatCompletionsProvider::new("direct", "fixture", "https://example.test/v1", "")
            .err()
            .unwrap()
            .code(),
        codes::MISSING_CREDENTIAL
    );
}

#[tokio::test]
async fn posts_chat_streams_replay_and_cancels_an_open_response() {
    tokio::time::timeout(Duration::from_secs(8), async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let local = listener.local_addr().unwrap();
        let base = format!("https://{local}/models/v1/");
        let mut provider = ChatCompletionsProvider::new("direct", "fixture", &base, KEY).unwrap();
        // The socket fixture tests HTTP messages locally. Production retains HTTPS-only TLS.
        provider.endpoint.set_scheme("http").unwrap();
        provider.client = Client::builder().no_proxy().build().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, body) = request(&listener).await;
            assert_eq!(body["model"], "fixture");
            assert_eq!(body["messages"], json!([{"role":"system","content":"Assigned fixture role"}]));
            assert_eq!(body["stream"], true);
            assert_eq!(body["stream_options"]["include_usage"], true);
            assert_eq!(body["max_completion_tokens"], 200);
            sse_headers(&mut socket).await;
            event(&mut socket, json!({"reasoning_content":"Check first."}), None).await;
            event(&mut socket, json!({"content":"Fixture output"}), Some("stop")).await;
            socket.write_all(b"data: [DONE]\r\n\r\n").await.unwrap();

            let (mut socket, next) = request(&listener).await;
            assert_eq!(next["messages"][0]["reasoning_content"], "Check first.");
            assert_eq!(next["messages"][0]["content"], "Fixture output");
            sse_headers(&mut socket).await;
            event(&mut socket, json!({"content":"Partial"}), None).await;
            assert_eq!(socket.read(&mut [0u8]).await.unwrap(), 0);
        });
        let cancel = CancellationToken::new();
        let call = provider.prepare_call(&config(), cancel.clone()).await.unwrap();
        let stream = provider.stream(call, LlmRequest {
            system: Some("Assigned fixture role".to_owned()), ..LlmRequest::default()
        }, cancel.clone());
        let mut assembler = BlockAssembler::new();
        for item in stream.collect().await {
            assembler.push(&item.unwrap());
        }
        let replay = assembler.replay_state().unwrap();
        let assistant = assembler.message("direct", "fixture", Some(json!(replay))).unwrap();
        assert_eq!(assistant.content[1], ContentBlock::Text { text: "Fixture output".to_owned() });
        let call = provider.prepare_call(&config(), cancel.clone()).await.unwrap();
        let mut stream = provider.stream(call, LlmRequest {
            messages: vec![Message::Assistant(assistant)], ..LlmRequest::default()
        }, cancel.clone());
        assert!(matches!(stream.next().await.unwrap().unwrap(), StreamChunk::BlockStart { .. }));
        assert!(matches!(stream.next().await.unwrap().unwrap(), StreamChunk::TextDelta { text, .. } if text == "Partial"));
        cancel.cancel();
        assert_eq!(stream.next().await.unwrap().unwrap_err().code(), codes::ABORTED);
        assert!(stream.next().await.is_none());
        server.await.unwrap();
    }).await.unwrap();
}
