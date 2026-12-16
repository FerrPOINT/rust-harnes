//! Durable command rejection before the command's operation starts.

use dsh_protocol::command::NativeCommand;
use dsh_protocol::events::{CommandDoneData, CommandDoneKind, SessionEventKind};
use dsh_protocol::ids::CommandId;
use dsh_protocol::jsonrpc::{CommandExecution, CommandResult};

use super::{EventDraft, LoopSession};
use crate::error::LoopError;

/// Whitespace recognized by Desktop command input and its native handlers.
pub fn command_whitespace(ch: char) -> bool {
    ch == '\u{feff}' || (ch != '\u{0085}' && ch.is_whitespace())
}

impl LoopSession {
    /// Record the rejected invocation without scheduling activity or changing session policy.
    pub async fn reject_command(
        &self,
        command: NativeCommand,
        name: &str,
        args: &str,
        text: String,
    ) -> Result<CommandExecution, LoopError> {
        let command_id = CommandId::new(uuid::Uuid::new_v4().to_string());
        let events = {
            let mut core = self.inner.core.lock().await;
            let events = [
                EventDraft::plain(SessionEventKind::CommandRun(command.invocation(
                    command_id.clone(),
                    name,
                    args,
                ))),
                EventDraft::plain(SessionEventKind::CommandDone(CommandDoneData {
                    command_id: command_id.clone(),
                    kind: CommandDoneKind::Error,
                    text: Some(text.clone()),
                    source_event_seq: None,
                })),
            ];
            let mut seq = core.next_seq;
            let events = events.map(|draft| {
                let event = draft.into_event(seq, &self.inner.clock);
                seq += 1;
                event
            });
            core.commit(&events).await?;
            events
        };
        for event in events {
            self.broadcast(&event).await;
        }
        self.flush().await?;
        Ok(CommandExecution {
            command_id,
            result: CommandResult::Error { text },
        })
    }
}
