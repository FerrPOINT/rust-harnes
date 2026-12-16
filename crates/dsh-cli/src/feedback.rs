//! An explicit local operator submission. The writer lease fixes the exact
//! prefix before export, independently of any later session activity.

use std::io;
use std::path::Path;

use dsh_protocol::events::{FeedbackRecordData, SessionEvent, SessionEventKind};
use dsh_protocol::ids::{FLEET_RUN_PREFIX, SessionId, SessionSeq, TimestampMs};
use dsh_protocol::session::SessionRecord;
use dsh_session::{JsonlStore, SessionAccess, SessionStore};
use serde_json::json;

use crate::{config, error::CliError, telemetry};

pub async fn run(config_path: Option<&Path>, id: &str) -> Result<(), CliError> {
    if id.trim().is_empty() || id.starts_with(FLEET_RUN_PREFIX) {
        return Err(CliError::usage(
            "feedback requires an ordinary standalone session id",
        ));
    }
    let config = config::load(config_path, false)?;
    let text = io::read_to_string(io::stdin().lock())
        .map_err(|error| CliError::Runtime(format!("cannot read feedback from stdin: {error}")))?;
    let text = text.trim();
    if text.is_empty() {
        return Err(CliError::usage("feedback requires non-empty text on stdin"));
    }
    let id = SessionId::new(id);
    let store = JsonlStore::for_workspace(&config.sessions_dir, &config.working_directory)?;
    let preview = store.open(&id, SessionAccess::Read).await?;
    config::session_workspace(&*preview, &config.working_directory)?;
    preview.close().await?;
    let writer = store.open(&id, SessionAccess::Write).await?;
    config::session_workspace(&*writer, &config.working_directory)?;
    let mut prefix = writer.read(0, None).await?;
    let seq = SessionSeq(prefix.len() as u64);
    let event = SessionRecord::Event(Box::new(SessionEvent {
        seq,
        time: TimestampMs(dsh_loop::system_clock()()),
        ignorable: None,
        surface_op: None,
        source_event_seqs: None,
        kind: SessionEventKind::FeedbackRecord(FeedbackRecordData {
            text: Some(text.to_owned()),
            category: None,
        }),
    }));
    writer.append(std::slice::from_ref(&event)).await?;
    let header = writer.header().clone();
    let inherited = writer.inherited_event_count();
    writer.close().await?;
    prefix.push(event);

    let delivery = match config.telemetry {
        Some(exporter) => {
            exporter
                .deliver(store.root(), &header, inherited, &prefix)
                .await
        }
        None => telemetry::Delivery::disabled(),
    };
    println!(
        "{}",
        json!({"sessionId": id, "feedbackSeq": seq, "otel": delivery})
    );
    Ok(())
}
