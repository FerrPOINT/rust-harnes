//! Edit the current DSH credential document under its shared writer lock.

mod lock;
mod private_file;

use std::collections::BTreeMap;
use std::fs::{DirBuilder, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use saphyr::Yaml;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tempfile::{NamedTempFile, PersistError};
use yaml_edit::{Document, Mapping};

use crate::credentials::{
    CredentialError, MAX_FILE_BYTES, STORE, invalid, is_credential_reference, is_record_key,
    parse_document, profile_home, read,
};
use lock::WriterLock;
use private_file::private_temp;

const LOCK_WAIT: Duration = Duration::from_secs(30);

/// One plugin-owned record in the version-1 DSH credential document.
/// Grant contents belong to the plugin named by the record key.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub enum CredentialRecord {
    ApiKey {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        key: Option<String>,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        env: BTreeMap<String, String>,
    },
    Grant {
        payload: Value,
    },
}

/// Durable, operator-side access. The running profile observes file changes
/// through its existing credential watcher.
#[derive(Clone)]
pub struct CredentialStore {
    pub(crate) path: PathBuf,
}

impl CredentialStore {
    /// Select the same harness home as the active CLI profile.
    pub fn for_profile() -> Result<Self, CredentialError> {
        let cwd = std::env::current_dir().map_err(CredentialError::InvocationDirectory)?;
        Ok(Self {
            path: profile_home(&cwd)?.join(STORE),
        })
    }

    /// Store the exact supplied text as a reference.
    pub fn set_reference(&self, name: &str, value: &str) -> Result<(), CredentialError> {
        self.check_reference(name)?;
        if value.is_empty() || value.len() > MAX_FILE_BYTES {
            return Err(invalid(
                &self.path,
                "expected a nonempty credential within the file size limit",
            ));
        }
        self.edit("refs", name, |previous| {
            let change = if previous.and_then(Yaml::as_str) == Some(value) {
                Edit::Unchanged
            } else {
                Edit::Set(Value::String(value.to_owned()))
            };
            Ok((change, ()))
        })
    }

    /// Read one exact UTF-8 value from an operator-owned stream.
    pub fn set_reference_from_input(
        &self,
        name: &str,
        input: impl Read,
    ) -> Result<(), CredentialError> {
        self.check_reference(name)?;
        let mut value = String::new();
        input
            .take((MAX_FILE_BYTES + 1) as u64)
            .read_to_string(&mut value)
            .map_err(|error| {
                invalid(
                    &self.path,
                    format!("could not read credential input: {error}"),
                )
            })?;
        self.set_reference(name, &value)
    }

    /// Remove a stored reference. Normal lookup then uses the lower layers.
    pub fn unset_reference(&self, name: &str) -> Result<(), CredentialError> {
        self.check_reference(name)?;
        self.delete("refs", name)
    }

    /// Read a plugin-owned credential from the current durable document.
    pub fn read_record(&self, name: &str) -> Result<Option<CredentialRecord>, CredentialError> {
        self.check_record(name)?;
        let text = read(&self.path, true)?;
        let (root, _) = parse_document(&self.path, text.as_deref().unwrap_or_default())?;
        self.decode(entry(root.as_ref(), "records", name))
    }

    /// Run a record mutation against the latest content under the writer
    /// lock. Returning no replacement leaves that record as it stands.
    pub fn modify_record<E: From<CredentialError>>(
        &self,
        name: &str,
        modify: impl FnOnce(Option<&CredentialRecord>) -> Result<Option<CredentialRecord>, E>,
    ) -> Result<Option<CredentialRecord>, E> {
        self.check_record(name)?;
        self.edit("records", name, |previous| {
            let current = self.decode(previous)?;
            let Some(replacement) = modify(current.as_ref())? else {
                return Ok((Edit::Unchanged, current));
            };
            if current.as_ref() == Some(&replacement) {
                return Ok((Edit::Unchanged, current));
            }
            let value = serde_json::to_value(&replacement)
                .map_err(|_| invalid(&self.path, "credential record cannot be encoded as JSON"))?;
            Ok((Edit::Set(value), Some(replacement)))
        })
    }

    /// Replace two related records in a single document commit. The operation
    /// sees the latest primary record under the shared writer lock.
    pub fn modify_record_pair<E: From<CredentialError>>(
        &self,
        primary: &str,
        related: &str,
        modify: impl FnOnce(
            Option<&CredentialRecord>,
        ) -> Result<(CredentialRecord, CredentialRecord), E>,
    ) -> Result<(), E> {
        let parent = self.parent()?;
        self.check_record(primary)?;
        self.check_record(related)?;
        if primary == related {
            return Err(invalid(&self.path, "related record keys must be distinct").into());
        }
        prepare_parent(parent).map_err(|error| write_error(&self.path, error))?;
        let _lock = WriterLock::acquire(&self.path, parent, LOCK_WAIT)?;
        let before = read(&self.path, true)?;
        let text = before.as_deref().unwrap_or_default();
        let (original, _) = parse_document(&self.path, text)?;
        let current = self.decode(entry(original.as_ref(), "records", primary))?;
        let (primary_record, related_record) = modify(current.as_ref())?;

        let next = [(primary, primary_record), (related, related_record)]
            .into_iter()
            .try_fold(text.to_owned(), |next, (name, record)| {
                let (root, _) = parse_document(&self.path, &next)?;
                let value = serde_json::to_value(record).map_err(|_| {
                    invalid(&self.path, "credential record cannot be encoded as JSON")
                })?;
                self.render_edit(&next, root.as_ref(), "records", name, Some(&value))
            })?;
        self.commit(parent, before.as_deref(), &next)?;
        Ok(())
    }

    /// Delete one plugin-owned record under the same writer lock as references.
    pub fn delete_record(&self, name: &str) -> Result<(), CredentialError> {
        self.check_record(name)?;
        self.delete("records", name)
    }

    fn check_reference(&self, name: &str) -> Result<(), CredentialError> {
        if is_credential_reference(name) {
            Ok(())
        } else {
            Err(invalid(&self.path, "invalid credential reference name"))
        }
    }

    fn check_record(&self, name: &str) -> Result<(), CredentialError> {
        if is_record_key(name) {
            Ok(())
        } else {
            Err(invalid(&self.path, "invalid credential record identifier"))
        }
    }

    fn decode(&self, node: Option<&Yaml<'_>>) -> Result<Option<CredentialRecord>, CredentialError> {
        node.map(|node| decode_record(&self.path, node)).transpose()
    }

    fn delete(&self, section: &str, name: &str) -> Result<(), CredentialError> {
        // Avoid creating a home just to delete a missing entry. Once a home
        // exists, an absent section or key is decided under the writer lock.
        if self
            .parent()?
            .try_exists()
            .map_err(|error| write_error(&self.path, error))?
        {
            self.edit(section, name, |previous| {
                Ok((
                    if previous.is_some() {
                        Edit::Delete
                    } else {
                        Edit::Unchanged
                    },
                    (),
                ))
            })
        } else {
            Ok(())
        }
    }

    fn parent(&self) -> Result<&Path, CredentialError> {
        self.path
            .parent()
            .ok_or_else(|| invalid(&self.path, "missing harness home directory"))
    }

    fn edit<T, E: From<CredentialError>>(
        &self,
        section: &str,
        name: &str,
        operation: impl FnOnce(Option<&Yaml<'_>>) -> Result<(Edit, T), E>,
    ) -> Result<T, E> {
        let parent = self.parent()?;
        prepare_parent(parent).map_err(|error| write_error(&self.path, error))?;
        let _lock = WriterLock::acquire(&self.path, parent, LOCK_WAIT)?;
        let before = read(&self.path, true)?;
        let text = before.as_deref().unwrap_or_default();
        let (original, _) = parse_document(&self.path, text)?;
        let (edit, result) = operation(entry(original.as_ref(), section, name))?;
        let value = match &edit {
            Edit::Unchanged => return Ok(result),
            Edit::Set(value) => Some(value),
            Edit::Delete => None,
        };
        let next = self.render_edit(text, original.as_ref(), section, name, value)?;
        self.commit(parent, before.as_deref(), &next)?;
        Ok(result)
    }

    fn render_edit(
        &self,
        text: &str,
        original: Option<&Yaml<'_>>,
        section: &str,
        name: &str,
        value: Option<&Value>,
    ) -> Result<String, CredentialError> {
        let next = render(&self.path, text, original, section, name, value)?;
        let (parsed, _) = parse_document(&self.path, &next)?;
        if entry(parsed.as_ref(), section, name)
            .and_then(yaml_json)
            .as_ref()
            != value
            || !others_preserved(original, parsed.as_ref(), section, name)
        {
            return Err(invalid(
                &self.path,
                "credential edit did not preserve the document",
            ));
        }
        drop(parsed);
        Ok(next)
    }

    fn commit(
        &self,
        parent: &Path,
        before: Option<&str>,
        next: &str,
    ) -> Result<(), CredentialError> {
        let io_error = |error| write_error(&self.path, error);
        if next.len() > MAX_FILE_BYTES {
            return Err(invalid(
                &self.path,
                "file exceeds the 1 MiB credential source limit",
            ));
        }
        let mut file = private_temp(parent).map_err(io_error)?;
        file.write_all(next.as_bytes()).map_err(io_error)?;
        file.as_file().sync_all().map_err(io_error)?;
        if read(&self.path, true)?.as_deref() != before {
            return Err(invalid(
                &self.path,
                "credential document changed during the edit; retry",
            ));
        }
        replace(file, &self.path).map_err(io_error)?;
        #[cfg(unix)]
        File::open(parent)
            .and_then(|directory| directory.sync_all())
            .map_err(|source| CredentialError::CommitSync {
                path: self.path.clone(),
                source,
            })?;
        Ok(())
    }
}

enum Edit {
    Unchanged,
    Delete,
    Set(Value),
}

fn prepare_parent(parent: &Path) -> io::Result<()> {
    let mut dirs = DirBuilder::new();
    dirs.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, MetadataExt};
        dirs.mode(0o700).create(parent)?;
        let metadata = std::fs::metadata(parent)?;
        if metadata.uid() != rustix::process::geteuid().as_raw() || metadata.mode() & 0o022 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "harness home must be owned by the current user and writable only by its owner",
            ));
        }
    }
    #[cfg(not(unix))]
    dirs.create(parent)?;
    Ok(())
}

fn replace(mut file: NamedTempFile<File>, path: &Path) -> io::Result<()> {
    // On Windows a reader or antivirus can briefly hold the destination.
    // Keep the already-synced replacement while retrying the rename.
    for (attempt, delay) in [20, 40, 80, 160, 200].into_iter().enumerate() {
        match file.persist(path) {
            Ok(_) => return Ok(()),
            Err(PersistError {
                error,
                file: pending,
            }) if cfg!(windows)
                && attempt < 4
                && matches!(error.raw_os_error(), Some(5 | 32 | 33)) =>
            {
                file = pending;
                std::thread::sleep(Duration::from_millis(delay));
            }
            Err(PersistError { error, .. }) => return Err(error),
        }
    }
    Err(io::Error::other(
        "credential store replacement did not settle",
    ))
}

fn render(
    path: &Path,
    original: &str,
    root: Option<&Yaml<'_>>,
    section: &str,
    name: &str,
    value: Option<&Value>,
) -> Result<String, CredentialError> {
    let editable = |text: &str| {
        text.parse::<Document>()
            .map_err(|_| invalid(path, "credential editor could not read this YAML document"))
    };
    let document = if root.is_none_or(Yaml::is_null) {
        let mut initial = original.to_owned();
        let scalar = root
            .and_then(|_| original.parse::<Document>().ok())
            .and_then(|document| document.as_scalar());
        if let Some(scalar) = scalar {
            let span = scalar.byte_range();
            initial.replace_range(span.start as usize..span.end as usize, "version: 1");
        } else {
            // A comment-only or marker-only document has no scalar node.
            // Insert a mapping before a possible document end marker.
            let closing = original
                .split_inclusive('\n')
                .scan(0, |offset, line| {
                    let start = *offset;
                    *offset += line.len();
                    Some((start, line))
                })
                .find(|(_, line)| {
                    line.strip_prefix("...").is_some_and(|tail| {
                        let tail = tail.trim();
                        tail.is_empty() || tail.starts_with('#')
                    })
                })
                .map_or(original.len(), |(offset, _)| offset);
            let mapping = if closing == 0 || original[..closing].ends_with('\n') {
                "version: 1\n"
            } else {
                "\nversion: 1\n"
            };
            initial.insert_str(closing, mapping);
        }
        editable(&initial)?
    } else {
        editable(original)?
    };
    if document.get("version").is_none() && !document.set("version", 1) {
        return Err(invalid(path, "credential editor expected a root mapping"));
    }
    let prior = document.get(section);
    match (prior.as_ref().and_then(|node| node.as_mapping()), value) {
        (Some(existing), Some(value)) => {
            let value = editable(&format!("value: {value}\n"))?
                .get("value")
                .ok_or_else(|| invalid(path, "credential editor could not encode the value"))?;
            existing.set(name, value);
        }
        (Some(existing), None) => {
            existing.remove(name);
        }
        (None, Some(value))
            if root
                .and_then(|node| node.as_mapping_get(section))
                .is_none_or(Yaml::is_null) =>
        {
            let value = editable(&format!("value: {value}\n"))?
                .get("value")
                .ok_or_else(|| invalid(path, "credential editor could not encode the value"))?;
            let next = Mapping::new();
            next.set(name, value);
            if !document.set(section, next) {
                return Err(invalid(
                    path,
                    "credential editor could not create the section",
                ));
            }
        }
        _ => {
            return Err(invalid(
                path,
                "credential editor cannot edit an indirect section",
            ));
        }
    }
    Ok(document.to_string())
}

fn entry<'a, 'text>(
    root: Option<&'a Yaml<'text>>,
    section: &str,
    name: &str,
) -> Option<&'a Yaml<'text>> {
    root?.as_mapping_get(section)?.as_mapping_get(name)
}

fn others_preserved(
    before: Option<&Yaml<'_>>,
    after: Option<&Yaml<'_>>,
    section: &str,
    name: &str,
) -> bool {
    let fields = |key: &Yaml<'_>| key.as_str() != Some(section) && key.as_str() != Some("version");
    let unchanged_section = |key: &Yaml<'_>| key.as_str() != Some(name);
    similar_entries(before, after, fields)
        && similar_entries(
            before.and_then(|root| root.as_mapping_get(section)),
            after.and_then(|root| root.as_mapping_get(section)),
            unchanged_section,
        )
}

fn similar_entries(
    before: Option<&Yaml<'_>>,
    after: Option<&Yaml<'_>>,
    keep: impl Fn(&Yaml<'_>) -> bool,
) -> bool {
    before
        .and_then(Yaml::as_mapping)
        .into_iter()
        .flatten()
        .filter(|(key, _)| keep(key))
        .eq(after
            .and_then(Yaml::as_mapping)
            .into_iter()
            .flatten()
            .filter(|(key, _)| keep(key)))
}

fn yaml_json(node: &Yaml<'_>) -> Option<Value> {
    match node {
        Yaml::Mapping(map) => map
            .iter()
            .map(|(key, value)| Some((key.as_str()?.to_owned(), yaml_json(value)?)))
            .collect::<Option<serde_json::Map<_, _>>>()
            .map(Value::Object),
        Yaml::Sequence(items) => items
            .iter()
            .map(yaml_json)
            .collect::<Option<Vec<_>>>()
            .map(Value::Array),
        Yaml::Value(_) if node.is_null() => Some(Value::Null),
        Yaml::Value(_) => node
            .as_str()
            .map(|text| Value::String(text.to_owned()))
            .or_else(|| node.as_integer().map(Value::from))
            .or_else(|| node.as_bool().map(Value::Bool))
            .or_else(|| {
                node.as_floating_point()
                    .and_then(serde_json::Number::from_f64)
                    .map(Value::Number)
            }),
        _ => None,
    }
}

pub(crate) fn decode_record(
    path: &Path,
    node: &Yaml<'_>,
) -> Result<CredentialRecord, CredentialError> {
    yaml_json(node)
        .and_then(|value| serde_json::from_value(value).ok())
        .ok_or_else(|| invalid(path, "credential record cannot be decoded"))
}

fn write_error(path: &Path, source: io::Error) -> CredentialError {
    CredentialError::Write {
        path: path.to_owned(),
        source,
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::{Arc, Barrier};

    use super::*;

    fn write_private(path: &Path, text: &str) {
        let mut file = private_temp(path.parent().unwrap()).unwrap();
        file.write_all(text.as_bytes()).unwrap();
        file.persist(path).unwrap();
    }

    #[test]
    fn edits_only_the_selected_reference_and_retains_records_and_comments() {
        let root = tempfile::tempdir().unwrap();
        let store = CredentialStore {
            path: root.path().join(STORE),
        };
        let tail = "# plugin-owned state\nrecords:\n  owner/test: {kind: grant, payload: {access: 'sample'}}\ncustom: {anchor: &keep [1, 2], peer: *keep}\n";
        write_private(
            &store.path,
            &format!("version: 1\nrefs:\n  FIRST: sample # keep this note\n{tail}"),
        );
        let value = "017\nline # retained \"quotes\" \\ backslash";
        store
            .set_reference_from_input("FIRST", value.as_bytes())
            .unwrap();
        store.set_reference("SECOND", "false").unwrap();
        let text = fs::read_to_string(&store.path).unwrap();
        assert!(text.contains("# keep this note"));
        assert!(text.ends_with(tail), "{text}");
        let (_, refs) = parse_document(&store.path, &text).unwrap();
        assert_eq!(refs["FIRST"], value);
        assert_eq!(refs["SECOND"], "false");
        store.unset_reference("SECOND").unwrap();
        let result = fs::read_to_string(&store.path).unwrap();
        assert!(result.ends_with(tail));
        assert!(!result.contains("SECOND"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&store.path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }

    #[test]
    fn record_mutation_reads_the_durable_record_and_preserves_its_neighbors() {
        let root = tempfile::tempdir().unwrap();
        let store = CredentialStore {
            path: root.path().join(STORE),
        };
        let name = "mcp/http";
        store.set_reference("PORT", "443").unwrap();
        store
            .modify_record::<CredentialError>(name, |old| {
                assert!(old.is_none());
                Ok(Some(CredentialRecord::Grant {
                    payload: serde_json::json!({"access": "fixture"} ),
                }))
            })
            .unwrap();
        store.modify_record::<CredentialError>(name, |old| {
            assert!(old == Some(&CredentialRecord::Grant { payload: serde_json::json!({"access": "fixture"}) }));
            Ok(Some(CredentialRecord::Grant { payload: serde_json::json!({"access": "replacement", "expires": 1690000000000_i64, "scopes": ["read"], "nested": {"a":false}}) }))
        }).unwrap();
        assert!(
            matches!(store.read_record(name).unwrap(), Some(CredentialRecord::Grant{payload})
            if payload["access"] == "replacement" && payload["nested"]["a"] == false)
        );
        let before = fs::read_to_string(&store.path).unwrap();
        let error = store.modify_record::<CredentialError>(name, |_| {
            Ok(Some(CredentialRecord::ApiKey {
                key: Some("".into()),
                env: BTreeMap::new(),
            }))
        });
        assert!(error.is_err());
        assert_eq!(fs::read_to_string(&store.path).unwrap(), before);
        store.delete_record(name).unwrap();
        assert!(store.read_record(name).unwrap().is_none());
        let after = fs::read_to_string(&store.path).unwrap();
        assert_eq!(
            parse_document(&store.path, &after).unwrap().1["PORT"],
            "443"
        );
    }

    #[test]
    fn concurrent_writers_reread_the_document_before_committing() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join(STORE);
        let ready = Arc::new(Barrier::new(6));
        let handles: Vec<_> = (0..6)
            .map(|id| {
                let store = CredentialStore { path: path.clone() };
                let ready = Arc::clone(&ready);
                std::thread::spawn(move || {
                    ready.wait();
                    store
                        .set_reference(&format!("REF_{id}"), &format!("value-{id}"))
                        .unwrap();
                })
            })
            .collect();
        for handle in handles {
            handle.join().unwrap();
        }
        let text = fs::read_to_string(&path).unwrap();
        let (_, refs) = parse_document(&path, &text).unwrap();
        assert_eq!(refs.len(), 6);
        assert!(!root.path().join(".credentials.yaml.lock").exists());
    }

    #[test]
    fn invalid_source_and_unproven_lock_are_never_replaced() {
        let root = tempfile::tempdir().unwrap();
        let store = CredentialStore {
            path: root.path().join(STORE),
        };
        let broken = "version: 1\nrefs: [sample-private";
        write_private(&store.path, broken);
        let error = store.set_reference("NAME", "new").unwrap_err();
        assert!(!format!("{error} {error:?}").contains("sample-private"));
        assert_eq!(fs::read_to_string(&store.path).unwrap(), broken);
        let lock = root.path().join(".credentials.yaml.lock");
        write_private(&lock, "uncertain\n");
        let outcome = WriterLock::acquire(&store.path, root.path(), Duration::from_millis(80));
        assert!(matches!(outcome, Err(CredentialError::LockTimeout { .. })));
        assert_eq!(fs::read_to_string(lock).unwrap(), "uncertain\n");
    }

    #[test]
    fn initializes_empty_documents_and_refuses_edits_that_change_an_alias_consumer() {
        for existing in [
            "# keep this note\n",
            "null # keep this note\n",
            "{} # keep this note\n",
        ] {
            let root = tempfile::tempdir().unwrap();
            let store = CredentialStore {
                path: root.path().join(STORE),
            };
            write_private(&store.path, existing);
            store.set_reference("FIRST", "value").unwrap();
            let next = fs::read_to_string(&store.path).unwrap();
            assert!(next.contains("# keep this note"));
            assert_eq!(
                parse_document(&store.path, &next).unwrap().1["FIRST"],
                "value"
            );
        }
        let root = tempfile::tempdir().unwrap();
        let store = CredentialStore {
            path: root.path().join(STORE),
        };
        let aliased = "version: 1\nrefs: &shared {FIRST: original}\nforeign: *shared\n";
        write_private(&store.path, aliased);
        assert!(store.set_reference("FIRST", "different").is_err());
        assert_eq!(fs::read_to_string(&store.path).unwrap(), aliased);
    }

    #[cfg(unix)]
    #[test]
    fn writer_takes_over_only_a_proven_exited_pid() {
        let root = tempfile::tempdir().unwrap();
        let store = CredentialStore {
            path: root.path().join(STORE),
        };
        let lock = root.path().join(".credentials.yaml.lock");
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let pid = child.id();
        child.wait().unwrap();
        write_private(&lock, &format!("{pid}\n"));
        store.set_reference("REF", "sample").unwrap();
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 1);
    }
}
