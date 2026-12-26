use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;

use dsh_protocol::lsp::LspConfig;

use super::LspError;

pub(super) struct Server {
    pub id: String,
    pub argv: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub options: Value,
    pub configuration: Value,
}

pub(super) struct Limits {
    pub locations: usize,
    pub result_chars: usize,
    pub query: Duration,
    pub message: usize,
    pub document: usize,
    pub shutdown: Duration,
}

pub(super) type Routes = HashMap<String, (Arc<Server>, String)>;

pub(super) fn resolve(settings: LspConfig) -> Result<(Routes, Limits), LspError> {
    if settings.servers.is_empty() {
        return Err(LspError::Config(
            "servers must contain a configured language server".into(),
        ));
    }
    for (field, value) in [
        ("maxLocations", settings.max_locations),
        ("maxResultChars", settings.max_result_chars),
        ("maxMessageBytes", settings.max_message_bytes),
        ("maxDocumentBytes", settings.max_document_bytes),
    ] {
        if value == 0 || value > u32::MAX as usize {
            return Err(LspError::Config(format!(
                "{field} must be a positive 32-bit integer"
            )));
        }
    }
    let duration = |field, ms| {
        if !(1..=i32::MAX as u64).contains(&ms) {
            return Err(LspError::Config(format!(
                "{field} must be a positive timer in milliseconds"
            )));
        }
        Ok(Duration::from_millis(ms))
    };
    let limits = Limits {
        locations: settings.max_locations,
        result_chars: settings.max_result_chars,
        query: duration("timeoutMs", settings.timeout_ms)?,
        message: settings.max_message_bytes,
        document: settings.max_document_bytes,
        shutdown: duration("shutdownTimeoutMs", settings.shutdown_timeout_ms)?,
    };
    let mut routes = HashMap::new();
    for (id, config) in settings.servers {
        if id.trim().is_empty() || config.extension_to_language.is_empty() {
            return Err(LspError::Config(
                "servers require an id and an extension mapping".into(),
            ));
        }
        if config
            .env
            .keys()
            .any(|key| key.is_empty() || key.contains(['=', '\0']))
            || config
                .env
                .values()
                .chain(config.args.iter())
                .any(|value| value.contains('\0'))
        {
            return Err(LspError::Config(format!(
                "server {id} has an invalid argument or environment entry"
            )));
        }
        let executable = resolve_executable(&config.command)
            .and_then(|path| path.to_str().map(str::to_owned))
            .ok_or_else(|| {
                LspError::Config(format!(
                    "cannot resolve executable for server {id}: {}",
                    config.command.display()
                ))
            })?;
        let server = Arc::new(Server {
            id,
            argv: std::iter::once(executable).chain(config.args).collect(),
            env: config.env,
            options: config.initialization_options.unwrap_or(Value::Null),
            configuration: config.configuration.unwrap_or(Value::Null),
        });
        for (extension, language) in config.extension_to_language {
            if !extension.starts_with('.')
                || extension.len() < 2
                || extension.contains(['/', '\\', '\0'])
                || extension != extension.to_ascii_lowercase()
                || language.trim().is_empty()
            {
                return Err(LspError::Config(format!(
                    "invalid extension mapping {extension:?} for {}",
                    server.id
                )));
            }
            if routes
                .insert(extension.clone(), (server.clone(), language))
                .is_some()
            {
                return Err(LspError::Config(format!(
                    "multiple language servers claim {extension}"
                )));
            }
        }
    }
    Ok((routes, limits))
}
fn resolve_executable(command: &Path) -> Option<PathBuf> {
    if command.is_absolute() {
        return executable(command);
    }
    if command.file_name()?.len() != command.as_os_str().len() {
        return None;
    }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .filter(|path| path.is_absolute())
        .find_map(|path| executable(&path.join(command)))
}

fn executable(path: &Path) -> Option<PathBuf> {
    #[cfg(windows)]
    let path = if path.extension().is_none() {
        path.with_extension("exe")
    } else {
        path.to_owned()
    };
    #[cfg(windows)]
    if !path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
    {
        return None;
    }
    let info = path.metadata().ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if info.permissions().mode() & 0o111 == 0 {
            return None;
        }
    }
    info.is_file().then(|| path.to_owned())
}
