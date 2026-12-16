use std::collections::HashMap;
use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};
use std::time::Duration;

use adotenv::{Dialect, parse_with};
use saphyr::{LoadableYamlNode, Yaml};
use sha2::{Digest, Sha256};
use thiserror::Error;
use tokio::sync::watch;

use crate::credential_store::{CredentialRecord, CredentialStore, decode_record};

pub(crate) const STORE: &str = ".credentials.yaml";
pub(crate) const MAX_FILE_BYTES: usize = 1024 * 1024;
const STORE_REFRESH_INTERVAL: Duration = Duration::from_secs(1);
type Values = HashMap<String, String>;
type Fingerprint = Option<[u8; 32]>;

/// The current stored references and the immutable launch layers.
pub struct Credentials {
    stored: watch::Sender<Arc<StoredCredentials>>,
    store: Option<CredentialStore>,
    inherited: Values,
    project: Values,
    home: Values,
}

/// Opaque store revision for a change subscription.
#[derive(Default, PartialEq)]
pub struct StoredCredentials {
    refs: Values,
    records: HashMap<String, CredentialRecord>,
}

/// One consistent view for resolving related values, such as a transport's
/// headers. The next operation can take a newer view.
pub struct CredentialSnapshot<'a> {
    source: &'a Credentials,
    stored: Arc<StoredCredentials>,
}

/// Credential-source failures. Parser messages can carry values, so the
/// public error uses only a location and fixed descriptions.
#[derive(Debug, Error)]
pub enum CredentialError {
    #[error("cannot locate the harness home; set DSH_HOME")]
    NoHome,
    #[error("cannot locate the invocation directory: {0}")]
    InvocationDirectory(#[source] io::Error),
    #[error("cannot read credential source {path}: {source}")]
    Read {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("credential source {path}: {reason}")]
    Invalid { path: PathBuf, reason: String },
    #[error("cannot write credential store {path}: {source}")]
    Write {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("credential store {path} was replaced; syncing its directory failed: {source}")]
    CommitSync {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("credential store writer lock timed out at {path}")]
    LockTimeout { path: PathBuf },
}

impl Credentials {
    /// Resolve the product's store and both dotenv layers from the
    /// invocation directory and the harness home.
    pub async fn load() -> Result<Arc<Self>, CredentialError> {
        let cwd = std::env::current_dir().map_err(CredentialError::InvocationDirectory)?;
        let home = profile_home(&cwd)?;
        let (credentials, watcher) = Self::from_paths(&home, &cwd, inherited())?;
        let credentials = Arc::new(credentials);
        tokio::spawn(watcher.run(Arc::downgrade(&credentials)));
        Ok(credentials)
    }

    /// Snapshot the inherited layer for embedded callers without a product
    /// harness home. The application supplies the full snapshot at startup.
    pub fn inherited() -> Self {
        Self {
            stored: watch::Sender::new(Arc::default()),
            store: None,
            inherited: inherited(),
            project: Values::new(),
            home: Values::new(),
        }
    }

    fn from_paths(
        home: &Path,
        cwd: &Path,
        inherited: Values,
    ) -> Result<(Self, StoreWatcher), CredentialError> {
        let path = home.join(STORE);
        let text = read(&path, true)?;
        let stored = match &text {
            Some(text) => parse_store(&path, text)?,
            None => StoredCredentials::default(),
        };
        let watcher = StoreWatcher {
            path: path.clone(),
            fingerprint: fingerprint(text.as_deref()),
            last_error: None,
        };
        Ok((
            Self {
                stored: watch::Sender::new(Arc::new(stored)),
                store: Some(CredentialStore { path }),
                inherited,
                project: read_dotenv(&cwd.join(".env")),
                home: if home == cwd {
                    Values::new()
                } else {
                    read_dotenv(&home.join(".env"))
                },
            },
            watcher,
        ))
    }

    /// Resolve one reference against the current store revision.
    pub fn resolve(&self, name: &str) -> Option<String> {
        self.snapshot().resolve(name).map(str::to_owned)
    }

    /// Capture the current store revision for one operation.
    pub fn snapshot(&self) -> CredentialSnapshot<'_> {
        CredentialSnapshot {
            source: self,
            stored: Arc::clone(&self.stored.borrow()),
        }
    }

    /// Subscribe to successful changes of stored references or records.
    pub fn changes(&self) -> watch::Receiver<Arc<StoredCredentials>> {
        self.stored.subscribe()
    }

    /// Access the durable record store selected at profile boot.
    pub fn store(&self) -> Option<&CredentialStore> {
        self.store.as_ref()
    }
}

impl CredentialSnapshot<'_> {
    /// A project dotenv entry shadows the home entry even if it is empty.
    pub fn resolve(&self, name: &str) -> Option<&str> {
        self.stored
            .refs
            .get(name)
            .or_else(|| {
                self.source
                    .inherited
                    .get(name)
                    .filter(|value| !value.is_empty())
            })
            .or_else(|| {
                self.source
                    .project
                    .get(name)
                    .or_else(|| self.source.home.get(name))
            })
            .filter(|value| !value.is_empty())
            .map(String::as_str)
    }

    /// Read a plugin-owned credential from this committed snapshot.
    pub fn record(&self, name: &str) -> Option<&CredentialRecord> {
        self.stored.records.get(name)
    }
}

struct StoreWatcher {
    path: PathBuf,
    fingerprint: Fingerprint,
    last_error: Option<String>,
}

impl StoreWatcher {
    async fn run(mut self, source: Weak<Credentials>) {
        loop {
            tokio::time::sleep(STORE_REFRESH_INTERVAL).await;
            if source.strong_count() == 0 {
                return;
            }
            let Ok((watcher, update)) = tokio::task::spawn_blocking(move || {
                let update = self.refresh();
                (self, update)
            })
            .await
            else {
                tracing::warn!("credential file refresh task failed");
                return;
            };
            self = watcher;
            let Some(source) = source.upgrade() else {
                return;
            };
            if let Some(update) = update {
                source.stored.send_if_modified(|previous| {
                    if previous.as_ref() == &update {
                        return false;
                    }
                    *previous = Arc::new(update);
                    true
                });
            }
        }
    }

    fn refresh(&mut self) -> Option<StoredCredentials> {
        match self.read_changed() {
            Ok(update) => {
                self.last_error = None;
                update
            }
            Err(error) => {
                let message = error.to_string();
                if self.last_error.as_ref() != Some(&message) {
                    tracing::warn!("{message}; keeping the last valid credential file");
                    self.last_error = Some(message);
                }
                None
            }
        }
    }

    fn read_changed(&mut self) -> Result<Option<StoredCredentials>, CredentialError> {
        let text = read(&self.path, true)?;
        let current = fingerprint(text.as_deref());
        if self.fingerprint == current {
            return Ok(None);
        }
        // Only a valid read advances the fingerprint; the next poll can
        // still admit the first valid bytes after an invalid edit.
        let next = match text {
            Some(text) => parse_store(&self.path, &text)?,
            None => StoredCredentials::default(),
        };
        self.fingerprint = current;
        Ok(Some(next))
    }
}

fn fingerprint(text: Option<&str>) -> Fingerprint {
    text.map(|text| Sha256::digest(text.as_bytes()).into())
}
fn user_home() -> Result<PathBuf, CredentialError> {
    std::env::home_dir().ok_or(CredentialError::NoHome)
}

pub(crate) fn profile_home(cwd: &Path) -> Result<PathBuf, CredentialError> {
    let configured = std::env::var_os("DSH_HOME")
        .filter(|value| !value.to_str().is_some_and(|text| text.trim().is_empty()));
    match configured {
        Some(path) => {
            let path = PathBuf::from(path);
            match path.strip_prefix("~") {
                Ok(relative) => Ok(user_home()?.join(relative)),
                Err(_) => Ok(cwd.join(path)),
            }
        }
        None => Ok(user_home()?.join(".dsh")),
    }
}

fn inherited() -> Values {
    std::env::vars_os()
        .filter_map(|(name, value)| Some((name.into_string().ok()?, value.into_string().ok()?)))
        .collect()
}

/// Credential names use the POSIX environment-identifier grammar.
pub fn is_credential_reference(name: &str) -> bool {
    let mut bytes = name.bytes();
    bytes
        .next()
        .is_some_and(|byte| byte.is_ascii_alphabetic() || byte == b'_')
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

pub(crate) fn invalid(path: &Path, reason: impl Into<String>) -> CredentialError {
    CredentialError::Invalid {
        path: path.to_owned(),
        reason: reason.into(),
    }
}

pub(crate) fn read(path: &Path, owner_only: bool) -> Result<Option<String>, CredentialError> {
    let io_error = |source| CredentialError::Read {
        path: path.to_owned(),
        source,
    };
    let result = open(path, owner_only);
    let file = match result {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(io_error(error)),
    };
    let meta = file.metadata().map_err(io_error)?;
    if !meta.is_file() {
        return Err(invalid(path, "expected a regular file"));
    }
    #[cfg(unix)]
    if owner_only {
        use std::os::unix::fs::MetadataExt;
        if meta.uid() != rustix::process::geteuid().as_raw() || meta.mode() & 0o077 != 0 {
            return Err(invalid(
                path,
                "file must be owned by the current user with mode 0600 or stricter",
            ));
        }
    }
    let mut bytes = Vec::new();
    file.take((MAX_FILE_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(io_error)?;
    if bytes.len() > MAX_FILE_BYTES {
        return Err(invalid(
            path,
            "file exceeds the 1 MiB credential source limit",
        ));
    }
    String::from_utf8(bytes)
        .map(Some)
        .map_err(|_| invalid(path, "expected UTF-8"))
}

#[cfg(unix)]
fn open(path: &Path, owner_only: bool) -> io::Result<File> {
    use rustix::fs::{Mode, OFlags, open};
    let mut flags = OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC;
    if owner_only {
        flags |= OFlags::NOFOLLOW;
    }
    Ok(File::from(open(path, flags, Mode::empty())?))
}

#[cfg(not(unix))]
fn open(path: &Path, owner_only: bool) -> io::Result<File> {
    if owner_only && std::fs::symlink_metadata(path)?.is_symlink() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a regular file",
        ));
    }
    File::open(path)
}

fn read_dotenv(path: &Path) -> Values {
    let text = match read(path, false) {
        Ok(Some(text)) => text,
        Ok(None) => return Values::new(),
        Err(error) => {
            tracing::warn!("{error}");
            return Values::new();
        }
    };
    let (doc, _) = parse_with(&text, Dialect::NODE_DOTENV);
    doc.effective_entries()
        .filter(|entry| is_credential_reference(entry.key()))
        .map(|entry| (entry.key().to_owned(), entry.value().to_owned()))
        .collect()
}

fn parse_store(path: &Path, text: &str) -> Result<StoredCredentials, CredentialError> {
    let (root, refs) = parse_document(path, text)?;
    let records = root
        .as_ref()
        .and_then(|root| root.as_mapping_get("records"))
        .and_then(Yaml::as_mapping)
        .into_iter()
        .flatten()
        .map(|(key, value)| {
            let key = key
                .as_str()
                .ok_or_else(|| invalid(path, "invalid credential record identifier"))?;
            Ok((key.to_owned(), decode_record(path, value)?))
        })
        .collect::<Result<_, CredentialError>>()?;
    Ok(StoredCredentials { refs, records })
}

pub(crate) fn parse_document<'a>(
    path: &Path,
    text: &'a str,
) -> Result<(Option<Yaml<'a>>, Values), CredentialError> {
    let documents = Yaml::load_from_str(text).map_err(|error| {
        let location = error.marker();
        invalid(
            path,
            format!(
                "invalid YAML at line {}, column {}",
                location.line(),
                location.col() + 1
            ),
        )
    })?;
    let mut documents = documents.into_iter();
    let root = match (documents.next(), documents.next()) {
        (None, None) => return Ok((None, Values::new())),
        (Some(root), None) => root,
        _ => return Err(invalid(path, "expected one YAML document")),
    };
    if root.is_null() || root.as_mapping().is_some_and(|entries| entries.is_empty()) {
        return Ok((Some(root), Values::new()));
    }
    if !root.is_mapping() {
        return Err(invalid(path, "expected one YAML mapping"));
    }
    if root.as_mapping_get("version").and_then(Yaml::as_integer) != Some(1) {
        return Err(invalid(path, "expected credential document version 1"));
    }
    for (field, _) in root.as_mapping().into_iter().flatten() {
        match field.as_str() {
            Some("version" | "refs" | "records") => {}
            Some(_) => {
                tracing::warn!(path = %path.display(), "credential store contains an unknown top-level field")
            }
            None => return Err(invalid(path, "expected string field names")),
        }
    }
    validate_records(&root).map_err(|reason| invalid(path, reason))?;
    let values = read_refs(root.as_mapping_get("refs")).map_err(|reason| invalid(path, reason))?;
    Ok((Some(root), values))
}

pub(crate) fn read_refs(node: Option<&Yaml<'_>>) -> Result<Values, &'static str> {
    let Some(node) = node.filter(|node| !node.is_null()) else {
        return Ok(Values::new());
    };
    node.as_mapping()
        .ok_or("expected a refs mapping")?
        .iter()
        .map(|(key, value)| {
            let key = key
                .as_str()
                .filter(|key| is_credential_reference(key))
                .ok_or("invalid credential reference name")?;
            let value = nonempty_text(value).ok_or("credential values must be nonempty strings")?;
            Ok((key.to_owned(), value.to_owned()))
        })
        .collect()
}

fn nonempty_text<'a>(node: &'a Yaml<'_>) -> Option<&'a str> {
    node.as_str().filter(|value| !value.is_empty())
}

fn validate_records(root: &Yaml<'_>) -> Result<(), &'static str> {
    let Some(records) = root
        .as_mapping_get("records")
        .filter(|node| !node.is_null())
    else {
        return Ok(());
    };
    let records = records.as_mapping().ok_or("expected a records mapping")?;
    for (key, record) in records {
        if !key.as_str().is_some_and(is_record_key) {
            return Err("invalid credential record identifier");
        }
        let fields = record
            .as_mapping()
            .ok_or("expected a credential record mapping")?;
        let kind = record.as_mapping_get("kind").and_then(Yaml::as_str);
        match kind {
            Some("api-key") => {
                for (field, value) in fields {
                    match field.as_str() {
                        Some("kind") => {}
                        Some("key") if nonempty_text(value).is_some() => {}
                        Some("env") if value.is_mapping() => {
                            read_refs(Some(value))?;
                        }
                        _ => return Err("invalid api-key record field"),
                    }
                }
            }
            Some("grant")
                if fields.len() == 2
                    && record.as_mapping_get("payload").is_some_and(json_value) => {}
            _ => return Err("invalid credential record kind or fields"),
        }
    }
    Ok(())
}

/// Whether a string addresses one plugin-owned credential record.
pub fn is_record_key(key: &str) -> bool {
    key.split_once('/')
        .is_some_and(|(owner, id)| record_segment(owner) && record_segment(id))
}

fn record_segment(text: &str) -> bool {
    let mut bytes = text.bytes();
    bytes.next().is_some_and(|byte| byte.is_ascii_lowercase())
        && bytes.all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
}

fn json_value(node: &Yaml<'_>) -> bool {
    match node {
        Yaml::Mapping(map) => map
            .iter()
            .all(|(key, value)| key.is_string() && json_value(value)),
        Yaml::Sequence(items) => items.iter().all(json_value),
        Yaml::Value(_) => node.as_floating_point().is_none_or(f64::is_finite),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    fn write_private(path: &Path, value: &str) {
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        use std::io::Write;
        options
            .open(path)
            .unwrap()
            .write_all(value.as_bytes())
            .unwrap();
    }

    #[test]
    fn resolves_current_dsh_sources_without_processing_dollar_expressions() {
        let home = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        write_private(
            &home.path().join(STORE),
            concat!(
                "version: 1\n",
                "refs:\n  PRIMARY: stored-value\n  MULTILINE: |-\n    line one\n    line two\n",
                "records:\n  llm-pi-ai/amazon-bedrock: {kind: api-key, env: {AWS_PROFILE: dev}}\n",
                "  llm-pi-ai/openai-codex: {kind: grant, payload: {access: sample, count: 1}}\n",
                "IGNORED: arbitrary\n",
            ),
        );
        fs::write(
            home.path().join(".env"),
            "HOME_ONLY=home\nDOT=home\nMASKED=home\n",
        )
        .unwrap();
        fs::write(
            project.path().join(".env"),
            "PRIMARY=project\nINHERITED=project\nDOT=before\nDOT=\"project_$PRIMARY\"\nMASKED=\n",
        )
        .unwrap();
        let inherited = [
            ("PRIMARY".into(), "inherited".into()),
            ("INHERITED".into(), "inherited".into()),
            ("DOT".into(), "".into()),
        ]
        .into();
        let (credentials, _) =
            Credentials::from_paths(home.path(), project.path(), inherited).unwrap();
        let credentials = credentials.snapshot();
        assert_eq!(credentials.resolve("PRIMARY"), Some("stored-value"));
        assert_eq!(credentials.resolve("MULTILINE"), Some("line one\nline two"));
        assert_eq!(credentials.resolve("INHERITED"), Some("inherited"));
        assert_eq!(credentials.resolve("DOT"), Some("project_$PRIMARY"));
        assert_eq!(credentials.resolve("HOME_ONLY"), Some("home"));
        assert_eq!(credentials.resolve("MASKED"), None);
        assert_eq!(credentials.resolve("IGNORED"), None);
    }

    #[test]
    fn watcher_admits_changes_and_deletions_only_after_secure_reads() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join(STORE);
        write_private(&path, "version: 1\nrefs: {VALUE: first}");
        let (_, mut watcher) =
            Credentials::from_paths(home.path(), home.path(), Values::new()).unwrap();
        assert!(watcher.refresh().is_none());
        fs::write(&path, "version: 1\nrefs: {VALUE: [incomplete").unwrap();
        assert!(watcher.refresh().is_none());
        assert!(watcher.last_error.is_some());
        fs::write(&path, "version: 1\nrefs: {VALUE: second}").unwrap();
        assert_eq!(watcher.refresh().unwrap().refs["VALUE"], "second");
        assert!(watcher.last_error.is_none());
        assert!(watcher.refresh().is_none());
        fs::remove_file(&path).unwrap();
        assert!(watcher.refresh().unwrap().refs.is_empty());
        assert!(watcher.refresh().is_none());
    }

    #[test]
    fn invalid_documents_never_return_source_values() {
        for document in [
            "ACCESS: test-confidential",
            "version: test-confidential",
            "version: 1\nrefs: {AUTH: test-confidential, AUTH: duplicate}",
            "version: 1\nrefs: {AUTH: [test-confidential]}",
            "version: 1\nrefs: {AUTH: 12345}",
            "version: 1\nrefs: {AUTH: ''}",
            "version: 1\nrecords: {owner/id: {kind: test-confidential}}",
            "version: 1\nrecords: {owner/id: {kind: grant, payload: .inf}}",
            "version: 1\nrefs: {AUTH: 'test-confidential}",
            "version: 1\n---\nrefs: {AUTH: test-confidential}",
        ] {
            let error = parse_store(Path::new(STORE), document).err().unwrap();
            assert!(!format!("{error} {error:?}").contains("test-confidential"));
        }
    }

    #[cfg(unix)]
    #[test]
    fn managed_store_requires_an_owner_only_regular_file() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let root = tempfile::tempdir().unwrap();
        let store = root.path().join(STORE);
        let target = root.path().join("target");
        write_private(&target, "version: 1");
        symlink(&target, &store).unwrap();
        assert!(read(&store, true).is_err());
        fs::remove_file(&store).unwrap();
        fs::rename(target, &store).unwrap();
        assert!(read(&store, true).unwrap().is_some());
        fs::set_permissions(&store, fs::Permissions::from_mode(0o640)).unwrap();
        let error = read(&store, true).unwrap_err();
        assert!(error.to_string().contains("owned by the current user"));
    }
}
