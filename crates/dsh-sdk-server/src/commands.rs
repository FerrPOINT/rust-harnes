//! Effective command descriptors selected by a trusted SDK profile.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use dsh_loop::session::{GoalCommand, command_whitespace};
use dsh_protocol::command::NativeCommand;
use dsh_protocol::ids::FLEET_RUN_PREFIX;

type Catalog = BTreeMap<String, String>;

/// The effective default and session-specific CLI command definitions.
#[derive(Debug, Clone)]
pub struct SdkCommandScopes {
    default: Catalog,
    sessions: BTreeMap<String, Catalog>,
    profile: Option<PathBuf>,
}

/// A malformed scoped definition from the trusted SDK profile.
#[derive(Debug, thiserror::Error)]
pub enum CommandScopeError {
    /// Only ordinary nonempty SDK session identities can select these definitions.
    #[error("invalid ordinary SDK command scope {0:?}")]
    Session(String),
    /// The registered name or definition id could not be used by the command catalog.
    #[error("invalid SDK command definition in scope {session:?} at {name:?}")]
    Definition {
        /// Session key.
        session: String,
        /// Configured command name.
        name: String,
    },
}

impl Default for SdkCommandScopes {
    fn default() -> Self {
        Self {
            default: NativeCommand::ALL
                .into_iter()
                .map(|command| (command.name().into(), command.definition_id().into()))
                .collect(),
            sessions: BTreeMap::new(),
            profile: None,
        }
    }
}

impl SdkCommandScopes {
    /// Bind effective command definitions for the selected sessions. The
    /// trusted profile path is canonicalized by the loader that read it.
    pub fn from_profile(
        profile: PathBuf,
        overrides: BTreeMap<String, BTreeMap<String, String>>,
    ) -> Result<Self, CommandScopeError> {
        let mut scopes = Self {
            profile: Some(profile),
            ..Self::default()
        };
        for (session, definitions) in overrides {
            if session.is_empty() || session.starts_with(FLEET_RUN_PREFIX) {
                return Err(CommandScopeError::Session(session));
            }
            let mut catalog = scopes.default.clone();
            for (name, id) in definitions {
                let mut bytes = name.bytes();
                let valid = bytes.next().is_some_and(|byte| byte.is_ascii_lowercase())
                    && bytes.all(|byte| {
                        byte.is_ascii_lowercase()
                            || byte.is_ascii_digit()
                            || matches!(byte, b'-' | b'_')
                    });
                if !valid || id.trim().is_empty() {
                    return Err(CommandScopeError::Definition { session, name });
                }
                catalog.insert(name, id);
            }
            scopes.sessions.insert(session, catalog);
        }
        Ok(scopes)
    }

    pub(crate) fn profile(&self) -> Option<&Path> {
        self.profile.as_deref()
    }

    pub(crate) fn resolve<'catalog, 'input>(
        &'catalog self,
        session: &str,
        text: &'input str,
    ) -> Option<SdkCommand<'catalog, 'input>> {
        let text = text.trim_matches(command_whitespace).strip_prefix('/')?;
        let separator = text.find(command_whitespace).unwrap_or(text.len());
        let (token, args) = text.split_at(separator);
        let catalog = self.sessions.get(session).unwrap_or(&self.default);
        let binding = if let Some(binding) = catalog.get_key_value(token) {
            binding
        } else {
            let definition = NativeCommand::ALL
                .into_iter()
                .find(|command| token == command.name() || token == command.chinese_alias())?
                .definition_id();
            catalog.iter().find(|(_, id)| id.as_str() == definition)?
        };
        let kind = NativeCommand::from_definition_id(binding.1)?;
        if matches!(kind, NativeCommand::Compact) && !args.is_empty()
            || matches!(kind, NativeCommand::Permission) && args.is_empty()
        {
            return None;
        }
        let args = match args.chars().next() {
            Some(ch) if !matches!(ch, ' ' | '\t' | '\r' | '\n') => {
                Cow::Owned(format!(" {}", &args[ch.len_utf8()..]))
            }
            _ => Cow::Borrowed(args),
        };
        Some(SdkCommand {
            kind,
            name: binding.0,
            args,
        })
    }
}

pub(crate) struct SdkCommand<'catalog, 'input> {
    pub kind: NativeCommand,
    pub name: &'catalog str,
    pub args: Cow<'input, str>,
}

impl SdkCommand<'_, '_> {
    pub fn accepts_images(&self) -> bool {
        match self.kind {
            NativeCommand::Plan => self.args.trim_matches(command_whitespace) != "off",
            NativeCommand::Goal => GoalCommand::parse(&self.args).accepts_attachments(),
            NativeCommand::Compact | NativeCommand::Permission => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SdkComposition;
    use dsh_session::JsonlStore;

    #[test]
    fn command_scope_profile_must_be_outside_the_initialized_workspace() {
        let scratch = tempfile::tempdir().unwrap();
        let workspace = scratch.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let path = workspace.join("profile.toml");
        std::fs::write(&path, "").unwrap();
        let scopes = SdkCommandScopes::from_profile(
            path.canonicalize().unwrap(),
            BTreeMap::from([(
                "session".into(),
                BTreeMap::from([(
                    "access".into(),
                    NativeCommand::Permission.definition_id().into(),
                )]),
            )]),
        )
        .unwrap();
        let composition = SdkComposition::new(JsonlStore::new(scratch.path().join("sessions")))
            .with_command_scopes(scopes);
        assert_eq!(
            composition
                .check_workspace(&workspace)
                .unwrap_err()
                .to_string(),
            "SDK command scopes require an explicit configuration file outside the workspace",
        );
    }
}
