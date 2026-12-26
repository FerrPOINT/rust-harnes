//! Authorization against the current DSH grant and client records.

mod authorization;

pub use authorization::authorize;

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use dsh_config::{CredentialError, CredentialRecord, CredentialStore, is_record_key};
use dsh_tools::CancelToken;
use reqwest::{Client, RequestBuilder, Response, StatusCode, Url, header};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::config::McpOAuthConfig;
use crate::credentials::CredentialRedactor;
use crate::error::{AuthorizationReason, McpOAuthError};

use AuthorizationReason::{Binding, Expired, Missing, Rejected, Scope};
use McpOAuthError::{AuthorizationRequired, Failed};

const MAX_REPLY: usize = 64 * 1024;

pub(crate) fn allowed_url(url: &Url) -> bool {
    let secure = url.scheme() == "https"
        || (url.scheme() == "http"
            && matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]")));
    secure
        && url.host().is_some()
        && url.username().is_empty()
        && url.password().is_none()
        && url.fragment().is_none()
}

fn endpoint(text: &str) -> Result<Url, McpOAuthError> {
    Url::parse(text).ok().filter(allowed_url).ok_or(Failed)
}

fn now_ms() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
        * 1_000.0
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Grant {
    version: u8,
    #[serde(rename = "type")]
    kind: String,
    id: Uuid,
    server_url: String,
    issuer: String,
    client_key: String,
    client_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    configured_client_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    configured_scope: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    resource: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    metadata: Option<Metadata>,
    tokens: Tokens,
    #[serde(skip_serializing_if = "Option::is_none")]
    expires_at: Option<f64>,
}

#[derive(Deserialize, Serialize)]
struct Registration {
    version: u8,
    #[serde(rename = "type")]
    kind: String,
    issuer: String,
    information: ClientInfo,
}

#[derive(Deserialize, Serialize)]
struct ClientInfo {
    client_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    client_secret: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    client_secret_expires_at: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    token_endpoint_auth_method: Option<String>,
}

#[derive(Deserialize, Serialize)]
struct Metadata {
    issuer: String,
    token_endpoint: String,
    #[serde(flatten)]
    optional: serde_json::Map<String, Value>,
}

#[derive(Deserialize, Serialize)]
struct Tokens {
    access_token: String,
    token_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    refresh_token: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    scope: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    expires_in: Option<f64>,
}

impl Tokens {
    fn valid(&self) -> bool {
        !self.access_token.is_empty()
            && self.token_type.eq_ignore_ascii_case("bearer")
            && self
                .refresh_token
                .as_ref()
                .is_none_or(|value| !value.is_empty())
            && self
                .expires_in
                .is_none_or(|seconds| seconds >= 0.0 && seconds.is_finite())
    }
}

impl From<CredentialError> for McpOAuthError {
    fn from(_: CredentialError) -> Self {
        Failed
    }
}

/// One MCP generation is tied to one immutable authorization identity.
pub(crate) struct OAuthSession {
    store: CredentialStore,
    config: McpOAuthConfig,
    server_url: String,
    id: Uuid,
    http: Client,
    redactor: Arc<CredentialRedactor>,
    closed: CancelToken,
}

impl OAuthSession {
    pub(crate) fn new(
        config: &McpOAuthConfig,
        server_url: &str,
        grant_id: Option<&str>,
        http: Client,
        redactor: Arc<CredentialRedactor>,
        closed: CancelToken,
    ) -> Result<Arc<Self>, McpOAuthError> {
        let store = redactor
            .store()
            .ok_or(McpOAuthError::CredentialsUnavailable)?
            .clone();
        let id = Uuid::parse_str(grant_id.ok_or(AuthorizationRequired(Missing))?)
            .map_err(|_| AuthorizationRequired(Binding))?;
        Ok(Arc::new(Self {
            store,
            config: config.clone(),
            server_url: server_url.to_owned(),
            id,
            http,
            redactor,
            closed,
        }))
    }

    fn grant(&self, record: Option<&CredentialRecord>) -> Result<Grant, McpOAuthError> {
        let Some(record) = record else {
            return Err(AuthorizationRequired(Missing));
        };
        let grant = match record {
            CredentialRecord::Grant { payload } => {
                serde_json::from_value::<Grant>(payload.clone()).ok()
            }
            _ => None,
        }
        .ok_or(AuthorizationRequired(Binding))?;
        let grant_matches = grant.version == 1
            && grant.kind == "mcp-oauth-grant"
            && grant.id == self.id
            && grant.server_url == self.server_url
            && grant.configured_client_id == self.config.client_id
            && grant.configured_scope == self.config.scope
            && grant
                .configured_client_id
                .as_ref()
                .is_none_or(|id| id == &grant.client_id)
            && !grant.client_id.trim().is_empty()
            && is_record_key(&grant.client_key)
            && grant.client_key.starts_with("mcp-client/")
            && grant.tokens.valid()
            && grant
                .expires_at
                .is_none_or(|at| at.is_finite() && at >= 0.0)
            && valid_resource(&grant);
        if !grant_matches {
            return Err(AuthorizationRequired(Binding));
        }
        self.redactor.remember(&grant.tokens.access_token);
        if let Some(refresh) = &grant.tokens.refresh_token {
            self.redactor.remember(refresh);
        }
        Ok(grant)
    }

    pub(crate) async fn token(
        self: &Arc<Self>,
        can_refresh: bool,
    ) -> Result<String, McpOAuthError> {
        let session = Arc::clone(self);
        let grant = tokio::task::spawn_blocking(move || {
            let record = session.store.read_record(&session.config.credential_key)?;
            session.grant(record.as_ref())
        })
        .await
        .map_err(|_| Failed)??;
        if grant.expires_at.is_some_and(|at| at <= now_ms()) {
            return if can_refresh {
                self.refresh(grant.tokens.access_token).await
            } else {
                Err(AuthorizationRequired(Expired))
            };
        }
        Ok(grant.tokens.access_token)
    }

    /// Keep the writer lock through the refresh exchange and persistence so
    /// two processes cannot consume the same rotating refresh token.
    pub(crate) async fn refresh(
        self: &Arc<Self>,
        sent_access: String,
    ) -> Result<String, McpOAuthError> {
        let session = Arc::clone(self);
        let runtime = tokio::runtime::Handle::current();
        tokio::task::spawn_blocking(move || {
            let record =
                session.store.modify_record::<McpOAuthError>(
                    &session.config.credential_key,
                    |record| {
                        let grant = session.grant(record)?;
                        if grant.tokens.access_token != sent_access {
                            return Ok(None);
                        }
                        if session.closed.is_cancelled() {
                            return Err(Failed);
                        }
                        let refresh = grant
                            .tokens
                            .refresh_token
                            .as_deref()
                            .ok_or(AuthorizationRequired(Expired))?;
                        let registration = session.registration(&grant)?;
                        // Once sent, finish the bounded exchange even if the caller
                        // stops waiting: a rotated refresh token must be committed.
                        let tokens =
                            runtime.block_on(session.exchange(&grant, &registration, refresh))?;
                        let mut payload = match record {
                            Some(CredentialRecord::Grant { payload }) => payload.clone(),
                            _ => return Err(AuthorizationRequired(Binding)),
                        };
                        let fields = payload
                            .as_object_mut()
                            .ok_or(AuthorizationRequired(Binding))?;
                        let expires_at = tokens
                            .expires_in
                            .map(|seconds| now_ms() + seconds * 1_000.0);
                        fields.insert("tokens".into(), json!({
                    "access_token": tokens.access_token,
                    "refresh_token": tokens.refresh_token.or(grant.tokens.refresh_token),
                    "token_type": tokens.token_type,
                    "scope": tokens.scope.or(grant.tokens.scope),
                    "expires_in": tokens.expires_in,
                }));
                        // The canonical DSH payload omits optional values.
                        if let Some(token_fields) =
                            fields.get_mut("tokens").and_then(Value::as_object_mut)
                        {
                            token_fields.retain(|_, value| !value.is_null());
                        }
                        match expires_at {
                            Some(at) => {
                                fields.insert("expiresAt".into(), json!(at));
                            }
                            None => {
                                fields.remove("expiresAt");
                            }
                        }
                        Ok(Some(CredentialRecord::Grant { payload }))
                    },
                )?;
            Ok(session.grant(record.as_ref())?.tokens.access_token)
        })
        .await
        .map_err(|_| Failed)?
    }

    fn registration(&self, grant: &Grant) -> Result<ClientInfo, McpOAuthError> {
        let record = self.store.read_record(&grant.client_key)?;
        let registration: Registration = match record {
            Some(CredentialRecord::Grant { payload }) => serde_json::from_value(payload).ok(),
            _ => None,
        }
        .ok_or(AuthorizationRequired(Binding))?;
        if registration.version != 1
            || registration.kind != "mcp-oauth-client"
            || registration.issuer != grant.issuer
            || registration.information.client_id != grant.client_id
        {
            return Err(AuthorizationRequired(Binding));
        }
        if let Some(secret) = &registration.information.client_secret {
            self.redactor.remember(secret);
            if registration
                .information
                .client_secret_expires_at
                .is_some_and(|seconds| seconds != 0.0 && seconds * 1_000.0 <= now_ms())
            {
                return Err(AuthorizationRequired(Rejected));
            }
        }
        Ok(registration.information)
    }

    async fn exchange(
        &self,
        grant: &Grant,
        client: &ClientInfo,
        refresh: &str,
    ) -> Result<Tokens, McpOAuthError> {
        let timeout = Duration::from_millis(self.config.request_timeout_ms);
        let metadata;
        let found = match &grant.metadata {
            Some(metadata) => metadata,
            None => {
                metadata = discover_metadata(&self.http, &grant.issuer, timeout).await?;
                &metadata
            }
        };
        if found.issuer != grant.issuer {
            return Err(AuthorizationRequired(Binding));
        }
        let request = self
            .http
            .post(endpoint(&found.token_endpoint)?)
            .timeout(timeout);
        let mut form = vec![("grant_type", "refresh_token"), ("refresh_token", refresh)];
        if let Some(resource) = &grant.resource {
            form.push(("resource", resource));
        }
        let tokens = exchange_tokens(request, form, client).await?;
        self.redactor.remember(&tokens.access_token);
        if let Some(refresh) = &tokens.refresh_token {
            self.redactor.remember(refresh);
        }
        Ok(tokens)
    }
}

async fn exchange_tokens<'a>(
    mut request: RequestBuilder,
    mut form: Vec<(&str, &'a str)>,
    client: &'a ClientInfo,
) -> Result<Tokens, McpOAuthError> {
    let method =
        client
            .token_endpoint_auth_method
            .as_deref()
            .unwrap_or(if client.client_secret.is_some() {
                "client_secret_basic"
            } else {
                "none"
            });
    match method {
        "none" if client.client_secret.is_none() => form.push(("client_id", &client.client_id)),
        "client_secret_basic" => {
            let secret = client
                .client_secret
                .as_deref()
                .filter(|value| !value.is_empty())
                .ok_or(AuthorizationRequired(Binding))?;
            request = request.basic_auth(component(&client.client_id), Some(component(secret)));
        }
        "client_secret_post" => {
            let secret = client
                .client_secret
                .as_deref()
                .filter(|value| !value.is_empty())
                .ok_or(AuthorizationRequired(Binding))?;
            form.push(("client_id", &client.client_id));
            form.push(("client_secret", secret));
        }
        _ => return Err(AuthorizationRequired(Binding)),
    }
    let response = request.form(&form).send().await.map_err(|_| Failed)?;
    let status = response.status();
    let body = body_json(response).await?;
    if !status.is_success() {
        return Err(
            if matches!(
                body["error"].as_str(),
                Some("invalid_grant" | "invalid_client" | "unauthorized_client")
            ) {
                AuthorizationRequired(Rejected)
            } else {
                Failed
            },
        );
    }
    let tokens: Tokens = serde_json::from_value(body).map_err(|_| Failed)?;
    if !tokens.valid() {
        return Err(Failed);
    }
    Ok(tokens)
}

async fn discover_metadata(
    http: &Client,
    issuer: &str,
    timeout: Duration,
) -> Result<Metadata, McpOAuthError> {
    let issuer_url = endpoint(issuer)?;
    if issuer_url.query().is_some() {
        return Err(AuthorizationRequired(Binding));
    }
    let path = issuer_url.path().trim_end_matches('/');
    for location in [
        format!("/.well-known/oauth-authorization-server{path}"),
        format!("/.well-known/openid-configuration{path}"),
        format!("{path}/.well-known/openid-configuration"),
    ] {
        let mut url = issuer_url.clone();
        url.set_path(&location);
        let response = http
            .get(url)
            .timeout(timeout)
            .send()
            .await
            .map_err(|_| Failed)?;
        if response.status().is_success() {
            let metadata: Metadata =
                serde_json::from_value(body_json(response).await?).map_err(|_| Failed)?;
            if metadata.issuer != issuer {
                return Err(AuthorizationRequired(Binding));
            }
            return Ok(metadata);
        }
        if response.status() != StatusCode::NOT_FOUND {
            return Err(Failed);
        }
    }
    Err(Failed)
}

fn component(text: &str) -> String {
    url::form_urlencoded::Serializer::new(String::new())
        .append_key_only(text)
        .finish()
}

fn valid_resource(grant: &Grant) -> bool {
    endpoint(&grant.issuer).is_ok()
        && grant.resource.as_ref().is_none_or(|resource| {
            endpoint(resource).is_ok_and(|resource| {
                endpoint(&grant.server_url).is_ok_and(|server| server == resource)
            })
        })
}

async fn body_json(mut response: Response) -> Result<Value, McpOAuthError> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| Failed)? {
        if body.len() + chunk.len() > MAX_REPLY {
            return Err(Failed);
        }
        body.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&body).map_err(|_| Failed)
}

pub(crate) fn scope_required(response: &Response) -> bool {
    response.status() == StatusCode::FORBIDDEN
        && challenges(response)
            .any(|(key, value)| key.eq_ignore_ascii_case("error") && value == "insufficient_scope")
}

fn challenges(response: &Response) -> impl Iterator<Item = (&str, String)> {
    response
        .headers()
        .get_all(header::WWW_AUTHENTICATE)
        .iter()
        .filter_map(|header| header.to_str().ok())
        .flat_map(bearer_parameters)
}

fn bearer_parameters(header: &str) -> impl Iterator<Item = (&str, String)> {
    let mut quoted = false;
    let mut escaped = false;
    let mut bearer = false;
    header
        .split(move |ch: char| {
            if escaped {
                escaped = false;
            } else if quoted && ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                quoted = !quoted;
            } else if !quoted && ch == ',' {
                return true;
            }
            false
        })
        .filter_map(move |part| {
            let mut parameter = part.trim();
            let (left, _) = parameter.split_once('=').unwrap_or((parameter, ""));
            if let Some((scheme, _)) = left.trim_end().split_once(char::is_whitespace) {
                bearer = scheme.eq_ignore_ascii_case("bearer");
                parameter = &parameter[scheme.len()..];
            } else if !parameter.contains('=') {
                bearer = parameter.eq_ignore_ascii_case("bearer");
            }
            let (key, value) = parameter.split_once('=')?;
            if !bearer {
                return None;
            }
            let mut value = value.trim();
            if let Some(unquoted) = value.strip_prefix('"') {
                value = unquoted.strip_suffix('"')?;
                let mut escaped = false;
                let decoded = value
                    .chars()
                    .filter(|ch| {
                        let keep = escaped || *ch != '\\';
                        escaped = !keep;
                        keep
                    })
                    .collect();
                return Some((key.trim(), decoded));
            }
            Some((key.trim(), value.to_owned()))
        })
}

pub(crate) fn rejected() -> McpOAuthError {
    AuthorizationRequired(Rejected)
}

pub(crate) fn insufficient_scope() -> McpOAuthError {
    AuthorizationRequired(Scope)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scope_challenge_ignores_the_realm_and_accepts_a_bearer_error_parameter() {
        let scope = |header| {
            bearer_parameters(header).any(|(key, value)| {
                key.eq_ignore_ascii_case("error") && value == "insufficient_scope"
            })
        };
        assert!(scope(
            "Basic realm=example, Bearer realm=\"tools\", error=\"insufficient_scope\""
        ));
        assert!(!scope(
            "Bearer realm=\"tools, error=insufficient_scope, and more\""
        ));
        assert!(!scope(
            "Bearer realm=tools, Basic realm=other, error=insufficient_scope"
        ));
    }

    #[test]
    fn oauth_endpoints_reject_cleartext_credentials_and_fragments() {
        for invalid in [
            "http://example.test/mcp",
            "https://name@example.test/mcp",
            "https://example.test/#hidden",
        ] {
            assert!(endpoint(invalid).is_err());
        }
        assert!(endpoint("http://127.0.0.1:1234/mcp").is_ok());
        assert!(endpoint("https://example.test/oauth").is_ok());
    }
}
