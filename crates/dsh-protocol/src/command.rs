//! Stable identities for the first-party commands available through the SDK.

use serde_json::{Map, Value};

use crate::events::{CommandRunData, CommandSource};
use crate::ids::CommandId;

/// A supported native command, independent of its effective registered name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativeCommand {
    /// Compact the session context.
    Compact,
    /// Select the session's permission preset.
    Permission,
    /// Select plan mode.
    Plan,
    /// Manage a persistent goal.
    Goal,
}

impl NativeCommand {
    /// The commands supplied by the default SDK profile.
    pub const ALL: [Self; 4] = [Self::Compact, Self::Permission, Self::Plan, Self::Goal];

    /// The default registered name.
    pub fn name(self) -> &'static str {
        match self {
            Self::Compact => "compact",
            Self::Permission => "permission",
            Self::Plan => "plan",
            Self::Goal => "goal",
        }
    }

    /// The Simplified Chinese input alias.
    pub fn chinese_alias(self) -> &'static str {
        match self {
            Self::Compact => "压缩",
            Self::Permission => "权限",
            Self::Plan => "计划",
            Self::Goal => "目标",
        }
    }

    /// The stable definition id shared with the upstream command registration.
    pub fn definition_id(self) -> &'static str {
        match self {
            Self::Compact => "@deepseek-ai/dsh-command-compact",
            Self::Permission => "@deepseek-ai/dsh-permission-presets",
            Self::Plan => "@deepseek-ai/dsh-plan-mode",
            Self::Goal => "@deepseek-ai/dsh-command-goal",
        }
    }

    /// Resolve a descriptor's definition id to an admitted SDK command.
    pub fn from_definition_id(id: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|command| command.definition_id() == id)
    }

    /// Create an audit record. Canonical names imply the id, while a changed
    /// name requires an explicit id for stable replay.
    pub fn invocation(self, command_id: CommandId, name: &str, args: &str) -> CommandRunData {
        let mut extra = Map::new();
        if name != self.name() {
            extra.insert(
                "definitionId".into(),
                Value::String(self.definition_id().into()),
            );
        }
        CommandRunData {
            command_id,
            name: name.into(),
            args: Some(args.into()),
            source: CommandSource {
                kind: "user".into(),
                extra,
            },
        }
    }

    /// Read the identity recorded by a native command.
    pub fn from_invocation(invocation: &CommandRunData) -> Option<Self> {
        match invocation.source.extra.get("definitionId") {
            Some(id) => id.as_str().and_then(Self::from_definition_id),
            None => Self::ALL
                .into_iter()
                .find(|command| command.name() == invocation.name),
        }
    }
}
