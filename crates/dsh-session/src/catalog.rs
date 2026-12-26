//! Native profile catalog selection shared by the launchers.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::error::SessionError;
use crate::jsonl::resolve_store_path;

/// Default catalog relative to the user home without an explicit DSH home.
pub const DEFAULT_SESSIONS_DIR: &str = ".dsh-rs/sessions";

/// Select the current catalog for a standalone SDK or CLI process.
pub fn default_sessions_dir() -> Result<PathBuf, SessionError> {
    let dsh_home = std::env::var_os("DSH_HOME")
        .filter(|value| !value.to_str().is_some_and(|text| text.trim().is_empty()));
    if let Some(home) = dsh_home {
        return profile_sessions_dir(Path::new(&home));
    }
    let home = std::env::home_dir().ok_or_else(|| {
        SessionError::InvalidInput(
            "cannot find the user home directory; set DSH_HOME or configure the session directory"
                .to_owned(),
        )
    })?;
    Ok(home.join(DEFAULT_SESSIONS_DIR))
}

/// Select the native catalog under an installed profile's home. An existing
/// source catalog must be imported offline before the first native launch.
pub fn profile_sessions_dir(home: &Path) -> Result<PathBuf, SessionError> {
    let home = std::path::absolute(home)?;
    let source = home.join("sessions");
    let native = resolve_store_path(&home.join("rust-sessions"))?;
    if let Ok(source) = source.canonicalize()
        && (native.starts_with(&source) || source.starts_with(&native))
    {
        return Err(SessionError::InvalidInput(
            "the native and source session catalogs must be disjoint".to_owned(),
        ));
    }
    if !has_entries(&native)? && has_entries(&source)? {
        return Err(SessionError::InvalidInput(format!(
            "import the existing session catalog {} into {} before starting Rust Harness",
            source.display(),
            native.display()
        )));
    }
    Ok(native)
}

fn has_entries(path: &Path) -> Result<bool, io::Error> {
    match fs::read_dir(path) {
        Ok(mut entries) => entries.next().transpose().map(|entry| entry.is_some()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}
