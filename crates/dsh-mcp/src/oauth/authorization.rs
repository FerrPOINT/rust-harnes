//! Operator-initiated authorization code flow for Streamable HTTP MCP.

use std::collections::BTreeMap;

use axum::extract::State;
use axum::http::Uri;
use axum::response::IntoResponse;
use axum::{Router, routing::get};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use dsh_config::Credentials;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tokio::time::timeout;

use super::*;
use crate::{McpError, ServerConfig, StreamableHttpConfig};

const CALLBACK: &str = "/mcp/oauth/callback";

/// Discover the configured server's authorization endpoints and open a bounded
/// loopback callback. `present` hands the URL to the operator. A verified grant
/// and its client registration become visible together in the profile store.
pub async fn authorize(
    server: &ServerConfig,
    credentials: Arc<Credentials>,
    present: impl FnOnce(&Url) -> std::io::Result<()>,
) -> Result<(), McpError> {
    server.validate()?;
    let redactor = CredentialRedactor::new(credentials);
    let resolved = redactor.bind(server, &redactor.binding(server))?;
    let ServerConfig::StreamableHttp(http) = resolved.as_ref() else {
        return Err(McpOAuthError::Interactive("requires Streamable HTTP").into());
    };
    let config = http.oauth.as_ref().ok_or(McpOAuthError::Interactive(
        "requires an OAuth profile for this server",
    ))?;
    let store = redactor
        .store()
        .ok_or(McpOAuthError::CredentialsUnavailable)?
        .clone();
    let key = config.credential_key.clone();
    let snapshot = tokio::task::spawn_blocking(move || {
        let current = store.read_record(&key)?;
        Ok::<_, CredentialError>((store, key, current))
    })
    .await
    .map_err(|_| Failed)?
    .map_err(McpOAuthError::from)?;
    let (store, key, previous) = snapshot;
    if matches!(previous, Some(CredentialRecord::ApiKey { .. })) {
        return Err(AuthorizationRequired(Binding).into());
    }

    let pending = timeout(
        Duration::from_millis(config.authorization_timeout_ms),
        receive_authorization(http, config, &redactor, present),
    )
    .await
    .map_err(|_| McpOAuthError::Interactive("timed out"))??;

    let runtime = tokio::runtime::Handle::current();
    let client_key = pending.client_key.clone();
    let config = config.clone();
    tokio::task::spawn_blocking(move || {
        store.modify_record_pair(&key, &client_key, |current| {
            if !same_authorization(previous.as_ref(), current) {
                return Err(McpOAuthError::Interactive(
                    "changed while this attempt was open",
                ));
            }
            // Only the attempt that can still publish its result may use its
            // one-time code. Keep the writer lock through the bounded exchange.
            runtime.block_on(pending.exchange(config))
        })
    })
    .await
    .map_err(|_| Failed)??;
    Ok(())
}

fn same_authorization(before: Option<&CredentialRecord>, after: Option<&CredentialRecord>) -> bool {
    match (before, after) {
        (
            Some(CredentialRecord::Grant { payload: before }),
            Some(CredentialRecord::Grant { payload: after }),
        ) => match (before["id"].as_str(), after["id"].as_str()) {
            (Some(before), Some(after)) => before == after,
            _ => before == after,
        },
        (None, None) => true,
        _ => false,
    }
}

#[derive(Deserialize)]
struct ProtectedResource {
    resource: String,
    authorization_servers: Vec<String>,
    scopes_supported: Option<Vec<String>>,
}

struct Discovery {
    resource: String,
    metadata: Metadata,
    scope: Option<String>,
}

async fn discover(
    client: &Client,
    server: &Url,
    headers: &BTreeMap<String, String>,
    config: &McpOAuthConfig,
    budget: Duration,
) -> Result<Discovery, McpOAuthError> {
    let mut request = client.get(server.clone()).timeout(budget);
    for (name, value) in headers {
        if !name.eq_ignore_ascii_case("accept") {
            let mut value = header::HeaderValue::try_from(value.as_str()).map_err(|_| Failed)?;
            value.set_sensitive(true);
            request = request.header(name.as_str(), value);
        }
    }
    let response = request
        .header(header::ACCEPT, "application/json, text/event-stream")
        .send()
        .await
        .map_err(|_| Failed)?;
    if response.status().is_redirection() {
        return Err(McpOAuthError::Interactive(
            "could not discover a resource through a redirect",
        ));
    }
    let mut challenge_metadata = None;
    let mut challenge_scope = None;
    if matches!(
        response.status(),
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
    ) {
        for (key, value) in challenges(&response) {
            if key.eq_ignore_ascii_case("resource_metadata") {
                if challenge_metadata.replace(value).is_some() {
                    return Err(AuthorizationRequired(Binding));
                }
            } else if key.eq_ignore_ascii_case("scope") && challenge_scope.replace(value).is_some()
            {
                return Err(AuthorizationRequired(Binding));
            }
        }
    }
    drop(response);

    let urls = if let Some(challenge) = challenge_metadata {
        vec![linked_endpoint(server, &challenge)?]
    } else {
        let mut path = server.clone();
        path.set_query(None);
        path.set_path(&format!(
            "/.well-known/oauth-protected-resource{}",
            server.path().trim_end_matches('/')
        ));
        let mut root = path.clone();
        root.set_path("/.well-known/oauth-protected-resource");
        if path == root {
            vec![root]
        } else {
            vec![path, root]
        }
    };
    let mut resource = None;
    for url in urls {
        let response = client
            .get(url)
            .timeout(budget)
            .send()
            .await
            .map_err(|_| Failed)?;
        if response.status().is_success() {
            resource = Some(
                serde_json::from_value::<ProtectedResource>(body_json(response).await?)
                    .map_err(|_| Failed)?,
            );
            break;
        }
        if response.status() != StatusCode::NOT_FOUND {
            return Err(McpOAuthError::Interactive(
                "could not read protected resource metadata",
            ));
        }
    }
    let resource = resource.ok_or(McpOAuthError::Interactive(
        "requires protected resource metadata",
    ))?;
    if endpoint(&resource.resource)? != *server {
        return Err(AuthorizationRequired(Binding));
    }
    let issuer = resource
        .authorization_servers
        .first()
        .ok_or(AuthorizationRequired(Binding))?;
    let issuer_url = linked_endpoint(server, issuer)?;
    let metadata = discover_metadata(client, issuer, budget).await?;
    linked_endpoint(&issuer_url, &metadata.token_endpoint)?;
    let scope = config.scope.clone().or(challenge_scope).or_else(|| {
        resource
            .scopes_supported
            .filter(|scopes| !scopes.is_empty())
            .map(|scopes| scopes.join(" "))
    });
    Ok(Discovery {
        resource: resource.resource,
        metadata,
        scope,
    })
}

fn linked_endpoint(source: &Url, target: &str) -> Result<Url, McpOAuthError> {
    let target = endpoint(target)?;
    if source.scheme() == "https" && target.scheme() != "https" {
        return Err(AuthorizationRequired(Binding));
    }
    Ok(target)
}

struct AuthorizationCode {
    client: Client,
    budget: Duration,
    server: Url,
    resource: String,
    metadata: Metadata,
    information: ClientInfo,
    client_key: String,
    code: String,
    redirect: String,
    verifier: String,
}

impl AuthorizationCode {
    async fn exchange(
        self,
        config: McpOAuthConfig,
    ) -> Result<(CredentialRecord, CredentialRecord), McpOAuthError> {
        let endpoint = linked_endpoint(
            &endpoint(&self.metadata.issuer)?,
            &self.metadata.token_endpoint,
        )?;
        let tokens = exchange_tokens(
            self.client.post(endpoint).timeout(self.budget),
            vec![
                ("grant_type", "authorization_code"),
                ("code", &self.code),
                ("redirect_uri", &self.redirect),
                ("code_verifier", &self.verifier),
                ("resource", &self.resource),
            ],
            &self.information,
        )
        .await?;
        let issuer = self.metadata.issuer.clone();
        let grant = Grant {
            version: 1,
            kind: "mcp-oauth-grant".into(),
            id: Uuid::new_v4(),
            server_url: self.server.into(),
            issuer: issuer.clone(),
            client_key: self.client_key,
            client_id: self.information.client_id.clone(),
            configured_client_id: config.client_id,
            configured_scope: config.scope,
            resource: Some(self.resource),
            metadata: Some(self.metadata),
            expires_at: tokens
                .expires_in
                .map(|seconds| now_ms() + seconds * 1_000.0),
            tokens,
        };
        let registration = Registration {
            version: 1,
            kind: "mcp-oauth-client".into(),
            issuer,
            information: self.information,
        };
        let record = |payload| CredentialRecord::Grant { payload };
        Ok((
            record(serde_json::to_value(grant).map_err(|_| Failed)?),
            record(serde_json::to_value(registration).map_err(|_| Failed)?),
        ))
    }
}

async fn receive_authorization(
    http: &StreamableHttpConfig,
    config: &McpOAuthConfig,
    redactor: &CredentialRedactor,
    present: impl FnOnce(&Url) -> std::io::Result<()>,
) -> Result<AuthorizationCode, McpOAuthError> {
    let server = endpoint(&http.url)?;
    let client = Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .build()
        .map_err(|_| Failed)?;
    let budget = Duration::from_millis(config.request_timeout_ms);
    let Discovery {
        resource,
        metadata,
        scope,
    } = discover(&client, &server, &http.headers, config, budget).await?;
    let issuer = endpoint(&metadata.issuer)?;
    let authorization_endpoint = metadata
        .optional
        .get("authorization_endpoint")
        .and_then(Value::as_str)
        .ok_or(McpOAuthError::Interactive(
            "metadata has no authorization endpoint",
        ))?;
    let mut authorization_url = linked_endpoint(&issuer, authorization_endpoint)?;
    if !metadata
        .optional
        .get("code_challenge_methods_supported")
        .and_then(Value::as_array)
        .is_some_and(|methods| methods.iter().any(|method| method == "S256"))
    {
        return Err(McpOAuthError::Interactive(
            "server metadata does not advertise S256 PKCE",
        ));
    }

    let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .map_err(|_| Failed)?;
    let authority = listener.local_addr().map_err(|_| Failed)?.to_string();
    let redirect = format!("http://{authority}{CALLBACK}");
    let information = register(&client, config, &metadata, &issuer, &redirect, budget).await?;
    let state = random_token()?;
    let verifier = random_token()?;
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    let mut parameters = vec![
        ("response_type", "code"),
        ("client_id", &information.client_id),
        ("redirect_uri", &redirect),
        ("state", &state),
        ("code_challenge", &challenge),
        ("code_challenge_method", "S256"),
        ("resource", &resource),
    ];
    if let Some(scope) = &scope {
        parameters.push(("scope", scope));
    }
    if authorization_url
        .query_pairs()
        .any(|(key, _)| parameters.iter().any(|(reserved, _)| key == *reserved) || key == "scope")
    {
        return Err(AuthorizationRequired(Binding));
    }
    authorization_url.query_pairs_mut().extend_pairs(parameters);
    if redactor.contains(authorization_url.as_str()) {
        return Err(McpOAuthError::Interactive(
            "URL contains a transport credential",
        ));
    }

    let (reply, code) = oneshot::channel();
    let context = Arc::new(Callback {
        authority,
        state,
        issuer: metadata.issuer.clone(),
        issuer_required: metadata
            .optional
            .get("authorization_response_iss_parameter_supported")
            .and_then(Value::as_bool)
            == Some(true),
        reply: std::sync::Mutex::new(Some(reply)),
    });
    let app = Router::new()
        .route(CALLBACK, get(callback))
        .with_state(context);
    let (stop, closed) = oneshot::channel::<()>();
    let serve = async {
        axum::serve(listener, app)
            .with_graceful_shutdown(async {
                let _ = closed.await;
            })
            .await
    };
    tokio::pin!(serve);
    present(&authorization_url).map_err(|_| Failed)?;
    let code = tokio::select! {
        result = code => result.map_err(|_| Failed)?,
        _ = &mut serve => Err(Failed),
    };
    let _ = stop.send(());
    let _ = timeout(Duration::from_millis(250), &mut serve).await;
    let code = code?;
    let binding = json!([
        server.as_str(),
        metadata.issuer,
        redirect,
        config.client_id,
        config.scope
    ]);
    let digest = Sha256::digest(serde_json::to_vec(&binding).map_err(|_| Failed)?);
    Ok(AuthorizationCode {
        client,
        budget,
        server,
        resource,
        metadata,
        information,
        client_key: format!("{}-client-{digest:x}", config.credential_key),
        code,
        redirect,
        verifier,
    })
}

async fn register(
    client: &Client,
    config: &McpOAuthConfig,
    metadata: &Metadata,
    issuer: &Url,
    redirect: &str,
    budget: Duration,
) -> Result<ClientInfo, McpOAuthError> {
    if let Some(client_id) = &config.client_id {
        return Ok(ClientInfo {
            client_id: client_id.clone(),
            client_secret: None,
            client_secret_expires_at: None,
            token_endpoint_auth_method: Some("none".into()),
        });
    }
    let registration = metadata
        .optional
        .get("registration_endpoint")
        .and_then(Value::as_str)
        .ok_or(McpOAuthError::Interactive(
            "requires a registered client ID or a registration endpoint",
        ))?;
    let mut request = json!({
        "client_name": "DeepSeek Harness",
        "redirect_uris": [redirect],
        "grant_types": ["authorization_code", "refresh_token"],
        "response_types": ["code"],
        "token_endpoint_auth_method": "none",
    });
    if let Some(scope) = &config.scope {
        request["scope"] = json!(scope);
    }
    let response = client
        .post(linked_endpoint(issuer, registration)?)
        .timeout(budget)
        .json(&request)
        .send()
        .await
        .map_err(|_| Failed)?;
    if !response.status().is_success() {
        return Err(McpOAuthError::Interactive(
            "client registration was rejected",
        ));
    }
    let value = body_json(response).await?;
    if let Some(redirects) = value.get("redirect_uris") {
        if redirects != &json!([redirect]) {
            return Err(AuthorizationRequired(Binding));
        }
    }
    let information: ClientInfo = serde_json::from_value(value).map_err(|_| Failed)?;
    if information.client_id.trim().is_empty() {
        return Err(AuthorizationRequired(Binding));
    }
    Ok(information)
}

fn random_token() -> Result<String, McpOAuthError> {
    let mut bytes = [0; 32];
    getrandom::fill(&mut bytes).map_err(|_| Failed)?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

struct Callback {
    authority: String,
    state: String,
    issuer: String,
    issuer_required: bool,
    reply: std::sync::Mutex<Option<oneshot::Sender<Result<String, McpOAuthError>>>>,
}

impl Callback {
    fn receive(&self, headers: &header::HeaderMap, uri: &Uri) -> (StatusCode, &'static str) {
        let bad = (StatusCode::BAD_REQUEST, "Invalid authorization callback");
        let Some(query) = uri.query().filter(|query| query.len() <= 8 * 1024) else {
            return bad;
        };
        if headers
            .get(header::HOST)
            .and_then(|host| host.to_str().ok())
            != Some(&self.authority)
        {
            return bad;
        }
        let mut parameters = BTreeMap::new();
        for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
            if matches!(key.as_ref(), "state" | "iss" | "code" | "error")
                && parameters.insert(key, value).is_some()
            {
                return bad;
            }
        }
        let Some(state) = parameters.get("state") else {
            return bad;
        };
        let issuer_matches = parameters
            .get("iss")
            .map_or(!self.issuer_required, |iss| iss == self.issuer.as_str());
        if !bool::from(state.as_bytes().ct_eq(self.state.as_bytes())) || !issuer_matches {
            return bad;
        }
        let result = match (parameters.remove("code"), parameters.remove("error")) {
            (Some(code), None) if !code.is_empty() => Ok(code.into_owned()),
            (None, Some(error)) if !error.is_empty() => {
                Err(McpOAuthError::Interactive("was declined or rejected"))
            }
            _ => return bad,
        };
        let Some(reply) = self
            .reply
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take()
        else {
            return (StatusCode::GONE, "Authorization callback already received");
        };
        let _ = reply.send(result);
        (
            StatusCode::OK,
            "Authorization response received. Check the terminal for the result.",
        )
    }
}

async fn callback(
    State(context): State<Arc<Callback>>,
    method: axum::http::Method,
    headers: header::HeaderMap,
    uri: Uri,
) -> impl IntoResponse {
    let (status, body) = if method == axum::http::Method::GET {
        context.receive(&headers, &uri)
    } else {
        (
            StatusCode::METHOD_NOT_ALLOWED,
            "Use GET for the authorization callback",
        )
    };
    (
        status,
        [
            (header::CACHE_CONTROL, "no-store"),
            (header::CONTENT_SECURITY_POLICY, "default-src 'none'"),
            (header::REFERRER_POLICY, "no-referrer"),
        ],
        body,
    )
}
