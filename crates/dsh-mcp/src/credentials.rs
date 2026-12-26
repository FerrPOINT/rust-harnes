//! Resolve operator-supplied transport references and protect the emitted diagnostics.

use std::borrow::Cow;
use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::future::pending;
use std::ops::Range;
use std::sync::{Arc, RwLock};

use dsh_config::{
    CredentialRecord, CredentialSnapshot, CredentialStore, Credentials, is_credential_reference,
};
use serde_json::Value;

use crate::config::ServerConfig;
use crate::error::McpError;

pub(crate) const TEMPLATE_START: &str = "${";
const MASK: &str = "[redacted]";

fn references(text: &str) -> impl Iterator<Item = Result<(Range<usize>, &str), &'static str>> {
    let mut offset = 0;
    std::iter::from_fn(move || {
        let start = text[offset..].find(TEMPLATE_START)? + offset;
        // After an invalid token the rest of the field is irrelevant.
        offset = text.len();
        let token = &text[start + TEMPLATE_START.len()..];
        let Some(end) = token.find('}') else {
            return Some(Err("unterminated credential template"));
        };
        let reference = token[..end]
            .strip_prefix("credential:")
            .filter(|reference| is_credential_reference(reference));
        let Some(reference) = reference else {
            return Some(Err(
                "expected a credential template of the form ${credential:REF}",
            ));
        };
        offset = start + TEMPLATE_START.len() + end + 1;
        Some(Ok((start..offset, reference)))
    })
}

pub(crate) fn validate(text: &str) -> Result<(), &'static str> {
    references(text).try_for_each(|token| token.map(drop))
}

/// Known credential values for one mounted server, including earlier
/// connection generations that may still have results in flight.
pub(crate) struct CredentialRedactor {
    source: Arc<Credentials>,
    known: RwLock<HashSet<String>>,
}

/// Exactly the references used by one transport. An absent value must still
/// be tracked so restoring it can wake a disconnected mount.
#[derive(Default)]
pub(crate) struct CredentialBinding {
    refs: HashMap<String, Option<String>>,
    grant: Option<(String, Option<String>)>,
}

impl CredentialBinding {
    pub(crate) fn has_references(&self) -> bool {
        !self.refs.is_empty() || self.grant.is_some()
    }

    pub(crate) fn grant_id(&self) -> Option<&str> {
        self.grant
            .as_ref()
            .and_then(|(_, identity)| identity.as_deref())
    }
}

impl Default for CredentialRedactor {
    fn default() -> Self {
        Self::new(Arc::new(Credentials::inherited()))
    }
}

impl CredentialRedactor {
    pub(crate) fn new(source: Arc<Credentials>) -> Self {
        Self {
            source,
            known: RwLock::default(),
        }
    }

    pub(crate) fn binding(&self, config: &ServerConfig) -> CredentialBinding {
        let snapshot = self.source.snapshot();
        let mut refs = HashMap::new();
        if config.expand_templates() {
            for (_, text) in config.clone().transport_fields() {
                for (_, name) in references(text).flatten() {
                    refs.entry(name.to_owned())
                        .or_insert_with(|| snapshot.resolve(name).map(str::to_owned));
                }
            }
        }
        let grant = config.oauth().map(|oauth| {
            (
                oauth.credential_key.clone(),
                grant_identity(&snapshot, &oauth.credential_key).map(str::to_owned),
            )
        });
        CredentialBinding { refs, grant }
    }

    pub(crate) async fn binding_changed(&self, previous: &CredentialBinding) -> CredentialBinding {
        if !previous.has_references() {
            return pending().await;
        }
        let mut changes = self.source.changes();
        loop {
            if let Some(binding) = self.updated_binding(previous) {
                return binding;
            }
            if changes.changed().await.is_err() {
                return pending().await;
            }
        }
    }

    pub(crate) fn updated_binding(
        &self,
        previous: &CredentialBinding,
    ) -> Option<CredentialBinding> {
        let snapshot = self.source.snapshot();
        let refs_changed = previous
            .refs
            .iter()
            .any(|(name, before)| before.as_deref() != snapshot.resolve(name));
        let identity_changed = previous
            .grant
            .as_ref()
            .is_some_and(|(key, before)| before.as_deref() != grant_identity(&snapshot, key));
        (refs_changed || identity_changed).then(|| CredentialBinding {
            refs: previous
                .refs
                .keys()
                .map(|name| (name.clone(), snapshot.resolve(name).map(str::to_owned)))
                .collect(),
            grant: previous.grant.as_ref().map(|(key, _)| {
                (
                    key.clone(),
                    grant_identity(&snapshot, key).map(str::to_owned),
                )
            }),
        })
    }

    pub(crate) fn store(&self) -> Option<&CredentialStore> {
        self.source.store()
    }

    pub(crate) fn bind<'a>(
        &self,
        raw: &'a ServerConfig,
        binding: &CredentialBinding,
    ) -> Result<Cow<'a, ServerConfig>, McpError> {
        if !raw.expand_templates() {
            return Ok(Cow::Borrowed(raw));
        }
        let mut wire = raw.clone();
        let mut values = HashSet::new();
        let server = raw.server_name();
        for (field, text) in wire.transport_fields() {
            let mut offset = 0;
            let mut resolved = String::new();
            for entry in references(text) {
                let (range, reference) = entry.map_err(|reason| McpError::InvalidConfig {
                    server: server.to_owned(),
                    field: field.clone(),
                    reason: reason.into(),
                })?;
                let value = binding
                    .refs
                    .get(reference)
                    .and_then(Option::as_deref)
                    .ok_or_else(|| McpError::CredentialNotFound {
                        server: server.to_owned(),
                        field: field.clone(),
                        reference: reference.to_owned(),
                    })?;
                if values.insert(value) {
                    self.remember(value);
                }
                resolved.push_str(&text[offset..range.start]);
                resolved.push_str(value);
                offset = range.end;
            }
            if offset != 0 {
                resolved.push_str(&text[offset..]);
                *text = resolved;
            }
        }
        wire.validate_transport(false)
            .map_err(|error| match error {
                McpError::InvalidConfig {
                    server,
                    field,
                    reason,
                } => McpError::InvalidConfig {
                    server,
                    field,
                    reason: self.redact(&reason),
                },
                error => error,
            })?;
        Ok(Cow::Owned(wire))
    }

    pub(crate) fn remember(&self, value: &str) {
        if value.is_empty() {
            return;
        }
        let mut known = self
            .known
            .write()
            .unwrap_or_else(|error| error.into_inner());
        known.insert(value.to_owned());
        known.insert(percent_encoded(value, b"0123456789ABCDEF"));
        known.insert(percent_encoded(value, b"0123456789abcdef"));
        if let Ok(quoted) = serde_json::to_string(value) {
            known.insert(quoted[1..quoted.len() - 1].to_owned());
        }
        if value.contains(['\n', '\r']) {
            known.extend(
                value
                    .lines()
                    .filter(|line| !line.is_empty())
                    .map(str::to_owned),
            );
        }
    }

    pub(crate) fn contains(&self, text: &str) -> bool {
        self.known
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .iter()
            .any(|secret| text.contains(secret))
    }

    pub(crate) fn redact(&self, text: &str) -> String {
        let known = self.known.read().unwrap_or_else(|error| error.into_inner());
        let mut remaining = text;
        let mut safe = String::new();
        while let Some((index, bytes)) = known
            .iter()
            .filter_map(|secret| remaining.find(secret).map(|index| (index, secret.len())))
            .min_by_key(|&(index, bytes)| (index, Reverse(bytes)))
        {
            safe.push_str(&remaining[..index]);
            safe.push_str(MASK);
            remaining = &remaining[index + bytes..];
        }
        safe.push_str(remaining);
        safe
    }

    /// Do not expose named keys containing a credential or conflate two
    /// redacted keys. Preserve the surrounding result and mark that object.
    pub(crate) fn redact_json(&self, value: &mut Value) -> bool {
        match value {
            Value::String(text) => {
                let safe = self.redact(text);
                if *text == safe {
                    return false;
                }
                *text = safe;
                true
            }
            Value::Array(values) => values
                .iter_mut()
                .fold(false, |changed, item| self.redact_json(item) || changed),
            Value::Object(object) => {
                if object.keys().any(|key| self.contains(key)) {
                    *value = Value::String(MASK.into());
                    return true;
                }
                object
                    .values_mut()
                    .fold(false, |changed, item| self.redact_json(item) || changed)
            }
            _ => false,
        }
    }
}

fn grant_identity<'a>(snapshot: &'a CredentialSnapshot<'_>, key: &str) -> Option<&'a str> {
    match snapshot.record(key)? {
        CredentialRecord::Grant { payload } => Some(payload["id"].as_str().unwrap_or_default()),
        CredentialRecord::ApiKey { .. } => Some(""),
    }
}

fn percent_encoded(value: &str, digits: &[u8; 16]) -> String {
    let mut encoded = String::new();
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&byte) {
            encoded.push(char::from(byte));
        } else {
            encoded.push('%');
            encoded.push(char::from(digits[(byte >> 4) as usize]));
            encoded.push(char::from(digits[(byte & 15) as usize]));
        }
    }
    encoded
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks_entire_tokens_including_unterminated_and_nested_templates() {
        assert!(validate("prefix ${credential:_PORT_1}/${credential:REF} suffix").is_ok());
        for invalid in [
            "${host}",
            "${credential:3NAME}",
            "${credential:MISSING",
            "${${credential:REF}}",
        ] {
            assert!(validate(invalid).is_err(), "{invalid:?}");
        }
    }

    #[test]
    fn redacts_raw_encoded_and_overlapping_values_without_reprocessing_the_marker() {
        let redactor = CredentialRedactor::default();
        redactor.remember("A:/é");
        redactor.remember("A:");
        redactor.remember("redacted");
        assert_eq!(
            redactor.redact("[A:/é A%3A%2F%C3%A9 A%3a%2f%c3%a9]"),
            "[[redacted] [redacted] [redacted]]"
        );
    }
}
