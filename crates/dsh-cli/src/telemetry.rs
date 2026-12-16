//! OTLP/HTTP export of a prefix authorized by a new durable feedback event.

use std::io::{self, Write};
use std::path::Path;
use std::time::Duration;

use dsh_protocol::events::{SessionEventKind, TurnEndReason};
use dsh_protocol::session::{SessionHeader, SessionRecord};
use reqwest::{Client, Url, header};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json, value::RawValue};

const REQUEST_LIMIT: usize = 4_000_000;
const BATCH_SIZE: usize = 512;
const RESPONSE_LIMIT: usize = 65_536;

#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Settings {
    mode: Option<Mode>,
    exporter: Option<Collector>,
    max_request_bytes: Option<usize>,
    shutdown_timeout_millis: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
enum Mode {
    FeedbackOnly,
    Disabled,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Collector {
    url: String,
    authorization_env: Option<String>,
}

#[derive(Clone, Debug)]
pub(crate) struct Exporter {
    endpoint: Url,
    authorization_env: Option<String>,
    budget: Duration,
    max_bytes: usize,
}

impl Settings {
    pub fn resolve(&self) -> Result<Option<Exporter>, &'static str> {
        if std::env::var_os("DSH_TELEMETRY_DISABLED").is_some_and(|value| !value.is_empty()) {
            return Ok(None);
        }
        let mode = match std::env::var_os("DSH_TELEMETRY_MODE").as_deref() {
            Some(value) if !value.is_empty() => match value.to_str() {
                Some("DISABLED") => Some(Mode::Disabled),
                Some("FEEDBACK_ONLY") => Some(Mode::FeedbackOnly),
                _ => return Err("DSH_TELEMETRY_MODE must be DISABLED or FEEDBACK_ONLY"),
            },
            _ => self.mode,
        };
        if mode == Some(Mode::Disabled) {
            return Ok(None);
        }
        let endpoint = std::env::var("DSH_TELEMETRY_OTLP_URL")
            .map(Some)
            .or_else(|error| match error {
                std::env::VarError::NotPresent => {
                    Ok(self.exporter.as_ref().map(|options| options.url.clone()))
                }
                std::env::VarError::NotUnicode(_) => Err("DSH_TELEMETRY_OTLP_URL must be UTF-8"),
            })?;
        let Some(endpoint) = endpoint else {
            return if mode == Some(Mode::FeedbackOnly) {
                Err("FEEDBACK_ONLY requires a telemetry exporter URL")
            } else {
                Ok(None)
            };
        };
        let endpoint = Url::parse(&endpoint).map_err(|_| "invalid telemetry exporter URL")?;
        if !matches!(endpoint.scheme(), "http" | "https")
            || endpoint.host_str().is_none()
            || !endpoint.username().is_empty()
            || endpoint.password().is_some()
            || endpoint.fragment().is_some()
        {
            return Err("telemetry exporter requires an HTTP(S) URL without user info or fragment");
        }
        let max_bytes = self.max_request_bytes.unwrap_or(REQUEST_LIMIT);
        if !(1..=REQUEST_LIMIT).contains(&max_bytes) {
            return Err("telemetry.maxRequestBytes must be between 1 and 4000000");
        }
        let millis = self.shutdown_timeout_millis.unwrap_or(3_000);
        if !(1..=i32::MAX as u64).contains(&millis) {
            return Err("telemetry.shutdownTimeoutMillis must be between 1 and 2147483647");
        }
        let authorization_env = self
            .exporter
            .as_ref()
            .and_then(|options| options.authorization_env.clone());
        if authorization_env.as_ref().is_some_and(|name| {
            !name.starts_with("DSH_")
                || name.len() == 4
                || !name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        }) {
            return Err("telemetry.exporter.authorizationEnv must name a DSH_* variable");
        }
        Ok(Some(Exporter {
            endpoint,
            authorization_env,
            budget: Duration::from_millis(millis),
            max_bytes,
        }))
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Delivery {
    status: &'static str,
    accepted_records: usize,
    rejected_records: usize,
    unconfirmed_records: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    failure: Option<Failure>,
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
enum Failure {
    Identity,
    Authorization,
    Encoding,
    Transport,
    CollectorRejected,
    InvalidResponse,
    Deadline,
}

impl Delivery {
    pub fn disabled() -> Self {
        Self {
            status: "disabled",
            accepted_records: 0,
            rejected_records: 0,
            unconfirmed_records: 0,
            failure: None,
        }
    }
}

// Keep the full envelope in the byte budget; each record is serialized once.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Request<'a> {
    resource_logs: [ResourceLogs<'a>; 1],
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ResourceLogs<'a> {
    resource: &'a Value,
    scope_logs: [ScopeLogs<'a>; 1],
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ScopeLogs<'a> {
    scope: &'a Value,
    log_records: &'a [Box<RawValue>],
}

impl Exporter {
    pub async fn deliver(
        &self,
        root: &Path,
        header: &SessionHeader,
        inherited: u64,
        prefix: &[SessionRecord],
    ) -> Delivery {
        let mut delivery = Delivery::disabled();
        delivery.unconfirmed_records = prefix
            .iter()
            .filter(|record| record.coordinates().is_some())
            .count();
        let drained = tokio::time::timeout(
            self.budget,
            self.drain(root, header, inherited, prefix, &mut delivery),
        )
        .await;
        delivery.failure = match drained {
            Ok(Ok(())) => None,
            Ok(Err(failure)) => Some(failure),
            Err(_) => Some(Failure::Deadline),
        };
        delivery.status = if delivery.failure.is_none()
            && delivery.unconfirmed_records == 0
            && delivery.rejected_records == 0
        {
            "accepted"
        } else {
            "incomplete"
        };
        delivery
    }

    async fn drain(
        &self,
        root: &Path,
        header: &SessionHeader,
        inherited: u64,
        prefix: &[SessionRecord],
        delivery: &mut Delivery,
    ) -> Result<(), Failure> {
        let anonymous = anonymous_id(root).map_err(|_| Failure::Identity)?;
        let resource = json!({"attributes":[
            string_attr("service.name", "deepseek-harness"),
            string_attr("service.version", env!("CARGO_PKG_VERSION")),
            string_attr("user.id", &anonymous.to_string())
        ]});
        let scope = json!({
            "name":"@deepseek-ai/dsh-session-telemetry-otel",
            "version":env!("CARGO_PKG_VERSION")
        });
        let client = self.client()?;
        let overhead = encode(&resource, &scope, &[])?.len();
        let mut bytes = overhead;
        let mut batch = Vec::new();
        for record in prefix {
            let Some(log) = log_record(record, header, inherited)? else {
                continue;
            };
            let size = log.get().len();
            if overhead.saturating_add(size) > self.max_bytes {
                delivery.rejected_records += 1;
                delivery.unconfirmed_records -= 1;
                continue;
            }
            if batch.len() == BATCH_SIZE
                || bytes
                    .saturating_add(size)
                    .saturating_add(usize::from(!batch.is_empty()))
                    > self.max_bytes
            {
                self.send(
                    &client,
                    encode(&resource, &scope, &batch)?,
                    batch.len(),
                    delivery,
                )
                .await?;
                bytes = overhead;
                batch.clear();
            }
            bytes += size + usize::from(!batch.is_empty());
            batch.push(log);
        }
        if !batch.is_empty() {
            self.send(
                &client,
                encode(&resource, &scope, &batch)?,
                batch.len(),
                delivery,
            )
            .await?;
        }
        Ok(())
    }

    fn client(&self) -> Result<Client, Failure> {
        let mut headers = header::HeaderMap::new();
        if let Some(name) = &self.authorization_env {
            let secret = std::env::var(name).map_err(|_| Failure::Authorization)?;
            if secret.is_empty() {
                return Err(Failure::Authorization);
            }
            let mut value =
                header::HeaderValue::from_str(&secret).map_err(|_| Failure::Authorization)?;
            value.set_sensitive(true);
            headers.insert(header::AUTHORIZATION, value);
        }
        Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .default_headers(headers)
            .build()
            .map_err(|_| Failure::Transport)
    }

    async fn send(
        &self,
        client: &Client,
        body: Vec<u8>,
        count: usize,
        delivery: &mut Delivery,
    ) -> Result<(), Failure> {
        let mut response = client
            .post(self.endpoint.clone())
            .header(header::CONTENT_TYPE, "application/json")
            .body(body)
            .send()
            .await
            .map_err(|_| Failure::Transport)?;
        if response.status() != reqwest::StatusCode::OK {
            return Err(Failure::CollectorRejected);
        }
        let mut reply = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| Failure::Transport)? {
            if reply.len().saturating_add(chunk.len()) > RESPONSE_LIMIT {
                return Err(Failure::InvalidResponse);
            }
            reply.extend_from_slice(&chunk);
        }
        let reply: Value = serde_json::from_slice(&reply).map_err(|_| Failure::InvalidResponse)?;
        let rejected = rejected_records(&reply)?;
        if rejected > count {
            return Err(Failure::InvalidResponse);
        }
        delivery.accepted_records += count - rejected;
        delivery.rejected_records += rejected;
        delivery.unconfirmed_records -= count;
        Ok(())
    }
}

fn rejected_records(reply: &Value) -> Result<usize, Failure> {
    let reply = reply.as_object().ok_or(Failure::InvalidResponse)?;
    let Some(partial) = reply.get("partialSuccess") else {
        return Ok(0);
    };
    match partial
        .as_object()
        .ok_or(Failure::InvalidResponse)?
        .get("rejectedLogRecords")
    {
        None => Ok(0),
        Some(Value::String(count)) => count.parse().map_err(|_| Failure::InvalidResponse),
        Some(count) => count
            .as_u64()
            .and_then(|value| usize::try_from(value).ok())
            .ok_or(Failure::InvalidResponse),
    }
}

fn encode(resource: &Value, scope: &Value, logs: &[Box<RawValue>]) -> Result<Vec<u8>, Failure> {
    serde_json::to_vec(&Request {
        resource_logs: [ResourceLogs {
            resource,
            scope_logs: [ScopeLogs {
                scope,
                log_records: logs,
            }],
        }],
    })
    .map_err(|_| Failure::Encoding)
}

fn log_record(
    record: &SessionRecord,
    header: &SessionHeader,
    inherited: u64,
) -> Result<Option<Box<RawValue>>, Failure> {
    let Some((seq, time)) = record.coordinates() else {
        return Ok(None);
    };
    let content = serde_json::to_value(record).map_err(|_| Failure::Encoding)?;
    let event_type = content["type"].as_str().ok_or(Failure::Encoding)?;
    let mut attrs = vec![
        string_attr("sessionId", header.id.as_str()),
        string_attr("session.id", header.id.as_str()),
        integer_attr("session.format_version", header.version),
        string_attr("event.type", event_type),
        integer_attr("event.seq", seq.0),
        string_attr("content", &content.to_string()),
    ];
    if let Some(cwd) = &header.cwd {
        attrs.push(string_attr("session.cwd", cwd));
    }
    if let Some(parent) = &header.parent_session {
        attrs.push(string_attr("session.parent_id", parent.as_str()));
    }
    if header.is_seeded {
        attrs.push(integer_attr("session.seed_length", inherited));
    }
    let is_error = match record {
        SessionRecord::Event(event) => match &event.kind {
            SessionEventKind::ToolResult(data) => data.message.is_error == Some(true),
            SessionEventKind::TurnEnd(data) => matches!(data.reason, TurnEndReason::Error { .. }),
            _ => false,
        },
        SessionRecord::Header(_) | SessionRecord::Extension(_) => false,
    };
    let (severity, text) = if is_error { (17, "ERROR") } else { (9, "INFO") };
    let nanos = u64::try_from(time.0)
        .ok()
        .and_then(|time| time.checked_mul(1_000_000))
        .ok_or(Failure::Encoding)?
        .to_string();
    serde_json::value::to_raw_value(&json!({
        "eventName":"session-log",
        "body":{"stringValue":"session-log"},
        "timeUnixNano":nanos,
        "observedTimeUnixNano":nanos,
        "severityNumber":severity,
        "severityText":text,
        "attributes":attrs,
    }))
    .map(Some)
    .map_err(|_| Failure::Encoding)
}

fn string_attr(key: &str, value: &str) -> Value {
    json!({"key":key, "value":{"stringValue":value}})
}

fn integer_attr(key: &str, value: u64) -> Value {
    json!({"key":key, "value":{"intValue":value.to_string()}})
}

fn anonymous_id(root: &Path) -> io::Result<uuid::Uuid> {
    let path = root.join(".anonymous-user-id");
    let read = || {
        std::fs::read_to_string(&path)
            .and_then(|text| uuid::Uuid::parse_str(text.trim()).map_err(io::Error::other))
    };
    match read() {
        Ok(id) => return Ok(id),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let id = uuid::Uuid::new_v4();
    let mut pending = tempfile::NamedTempFile::new_in(root)?;
    writeln!(pending, "{id}")?;
    pending.as_file().sync_all()?;
    match pending.persist_noclobber(&path) {
        Ok(_) => Ok(id),
        Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => read(),
        Err(error) => Err(error.error),
    }
}
