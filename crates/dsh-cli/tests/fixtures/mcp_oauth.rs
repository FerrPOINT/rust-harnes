use std::collections::BTreeMap;

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use reqwest::Url;
use sha2::{Digest, Sha256};
use tokio::process::Child;

use super::*;

const CODE: &str = "fixture-authorization-code";
const ACCESS: &str = "fixture-fresh-access";
const REFRESH: &str = "fixture-fresh-refresh";

struct Issuer {
    base: String,
    resource: String,
    dynamic: bool,
    pending: Mutex<BTreeMap<String, String>>,
    registrations: Mutex<Vec<String>>,
}

fn assert_no_resource_headers(headers: &HeaderMap) {
    assert!(!headers.contains_key("x-mcp-resource-only"));
    assert!(!headers.contains_key("authorization"));
}

async fn authorization_metadata(
    State(issuer): State<Arc<Issuer>>,
    headers: HeaderMap,
) -> Json<Value> {
    assert_no_resource_headers(&headers);
    Json(json!({
        "issuer":issuer.base,
        "authorization_endpoint":format!("{}/authorize?channel=cli", issuer.base),
        "registration_endpoint":format!("{}/register", issuer.base),
        "token_endpoint":format!("{}/token", issuer.base),
        "code_challenge_methods_supported":["S256"],
        "authorization_response_iss_parameter_supported":true,
        "response_types_supported":["code"],
    }))
}

async fn register(
    State(issuer): State<Arc<Issuer>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Json<Value> {
    assert!(issuer.dynamic);
    assert_no_resource_headers(&headers);
    assert_eq!(body["token_endpoint_auth_method"], "none");
    assert_eq!(
        body["grant_types"],
        json!(["authorization_code", "refresh_token"])
    );
    let callback = body["redirect_uris"][0].as_str().unwrap();
    issuer
        .registrations
        .lock()
        .unwrap()
        .push(callback.to_owned());
    Json(
        json!({"client_id":"new-client", "redirect_uris":[callback], "token_endpoint_auth_method":"none"}),
    )
}

async fn issue_token(
    State(issuer): State<Arc<Issuer>>,
    headers: HeaderMap,
    body: Bytes,
) -> Json<Value> {
    assert_no_resource_headers(&headers);
    let form: BTreeMap<_, _> = Url::parse(&format!(
        "http://127.0.0.1/?{}",
        std::str::from_utf8(&body).unwrap()
    ))
    .unwrap()
    .query_pairs()
    .into_owned()
    .collect();
    assert_eq!(form["grant_type"], "authorization_code");
    assert_eq!(form["code"], CODE);
    assert_eq!(form["resource"], issuer.resource);
    assert_eq!(
        form["client_id"],
        if issuer.dynamic {
            "new-client"
        } else {
            "existing-client"
        }
    );
    assert_eq!(form["code_verifier"].len(), 43);
    let digest = URL_SAFE_NO_PAD.encode(Sha256::digest(form["code_verifier"].as_bytes()));
    assert_eq!(
        issuer
            .pending
            .lock()
            .unwrap()
            .remove(&form["redirect_uri"])
            .unwrap(),
        digest
    );
    Json(
        json!({"access_token":ACCESS,"token_type":"Bearer","refresh_token":REFRESH,"expires_in":3600}),
    )
}

struct Resource {
    url: String,
    issuer: String,
    dynamic: bool,
}

async fn challenge(State(resource): State<Arc<Resource>>, headers: HeaderMap) -> impl IntoResponse {
    assert_eq!(headers["x-mcp-resource-only"], "fixture-local-header");
    assert!(!headers.contains_key("authorization"));
    let challenge = if resource.dynamic {
        format!(
            "Basic realm=example, Bearer scope=\"tools call\", resource_metadata=\"{}/resource\"",
            resource.issuer
        )
    } else {
        "Bearer realm=example, scope=\"tools call\"".into()
    };
    (StatusCode::UNAUTHORIZED, [("www-authenticate", challenge)])
}

async fn protected_resource(
    State(resource): State<Arc<Resource>>,
    headers: HeaderMap,
) -> Json<Value> {
    assert_no_resource_headers(&headers);
    Json(
        json!({"resource":resource.url,"authorization_servers":[resource.issuer],"scopes_supported":["metadata-only"]}),
    )
}

async fn call_mcp(headers: HeaderMap, Json(request): Json<Value>) -> impl IntoResponse {
    assert_eq!(headers["authorization"], format!("Bearer {ACCESS}"));
    assert_eq!(headers["x-mcp-resource-only"], "fixture-local-header");
    let result = match request["method"].as_str().unwrap() {
        "initialize" => json!({
            "protocolVersion":dsh_mcp::PROTOCOL_VERSION,
            "serverInfo":{"name":"oauth-fixture","version":"1.0.0"},
            "capabilities":{"tools":{}}
        }),
        "notifications/initialized" => return (StatusCode::ACCEPTED, Json(Value::Null)),
        "tools/list" => json!({"tools":[{"name":"ping","inputSchema":{"type":"object"}}]}),
        "tools/call" => {
            json!({"content":[{"type":"text","text":format!("authorized ping {ACCESS} {REFRESH}")}]})
        }
        method => panic!("unexpected MCP method {method}"),
    };
    (
        StatusCode::OK,
        Json(json!({"jsonrpc":"2.0","id":request["id"],"result":result})),
    )
}

async fn start_authorization(root: &Path, home: &Path, config: &Path) -> (Child, Url) {
    let mut child = dsh_rs(root)
        .env_remove("DEEPSEEK_API_KEY")
        .env("DSH_HOME", home)
        .env("DSH_CONFIG_FILE", config)
        .args(["mcp", "authorize", "fixture"])
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    stdout.read_line(&mut line).await.unwrap();
    if !line.starts_with("Open this URL") {
        let output = child.wait_with_output().await.unwrap();
        panic!(
            "authorization did not start: {line} {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    line.clear();
    stdout.read_line(&mut line).await.unwrap();
    child.stdout = Some(stdout.into_inner());
    (child, Url::parse(line.trim()).unwrap())
}

fn browser_callback(issuer: &Issuer, url: &Url, scope: &str) -> (Url, String) {
    assert_eq!(url.path(), "/authorize");
    assert_eq!(url.origin(), Url::parse(&issuer.base).unwrap().origin());
    let query: BTreeMap<_, _> = url.query_pairs().into_owned().collect();
    assert_eq!(query["channel"], "cli");
    assert_eq!(query["response_type"], "code");
    assert_eq!(query["scope"], scope);
    assert_eq!(query["resource"], issuer.resource);
    assert_eq!(query["code_challenge_method"], "S256");
    assert_eq!(query["state"].len(), 43);
    assert!(!url.as_str().contains(CODE));
    assert!(!url.as_str().contains("fixture-local-header"));
    let mut redirect = Url::parse(&query["redirect_uri"]).unwrap();
    assert_eq!(redirect.host_str(), Some("127.0.0.1"));
    assert_eq!(redirect.path(), "/mcp/oauth/callback");
    issuer
        .pending
        .lock()
        .unwrap()
        .insert(redirect.to_string(), query["code_challenge"].clone());
    redirect
        .query_pairs_mut()
        .extend_pairs([("iss", issuer.base.as_str()), ("code", CODE)]);
    (redirect, query["state"].clone())
}

async fn scenario(dynamic: bool) {
    let resource_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let issuer_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let resource_base = format!("http://{}", resource_listener.local_addr().unwrap());
    let issuer = Arc::new(Issuer {
        base: format!("http://{}", issuer_listener.local_addr().unwrap()),
        resource: format!("{resource_base}/mcp"),
        dynamic,
        pending: Mutex::default(),
        registrations: Mutex::default(),
    });
    let resource = Arc::new(Resource {
        url: issuer.resource.clone(),
        issuer: issuer.base.clone(),
        dynamic,
    });
    let app = Router::new()
        .route("/mcp", get(challenge).post(call_mcp))
        .route(
            "/.well-known/oauth-protected-resource",
            get(protected_resource),
        )
        .with_state(Arc::clone(&resource));
    let issuer_app = Router::new()
        .route(
            "/.well-known/oauth-authorization-server",
            get(authorization_metadata),
        )
        .route("/register", post(register))
        .route("/token", post(issue_token))
        .with_state(Arc::clone(&issuer))
        .merge(
            Router::new()
                .route("/resource", get(protected_resource))
                .with_state(resource),
        );
    let resource_task =
        tokio::spawn(async move { axum::serve(resource_listener, app).await.unwrap() });
    let issuer_task =
        tokio::spawn(async move { axum::serve(issuer_listener, issuer_app).await.unwrap() });

    let mock = MockLlm::start(vec![
        sse_tool_calls(&[("ping", "mcp__fixture__ping", json!({}))]),
        sse_text_reply("FRESH_MCP_GRANT_OK"),
    ])
    .await;
    let scratch = tempfile::tempdir().unwrap();
    let root = scratch.path();
    let home = root.join("home");
    let credentials = home.join(".credentials.yaml");
    let config = write_config(root, &mock.base_url());
    let settings = std::fs::read_to_string(&config).unwrap()
        + &mcp_server_setting("fixture", &resource_base)
        + if dynamic {
            "oauth = {credentialKey = \"mcp-client/fixture\", authorizationTimeoutMs = 15000}\n"
        } else {
            "oauth = {credentialKey = \"mcp-client/fixture\", clientId = \"existing-client\", scope = \"configured\", authorizationTimeoutMs = 15000}\n"
        }
        + "[mcp.headers]\nx-mcp-resource-only = \"fixture-local-header\"\n";
    std::fs::write(&config, settings).unwrap();

    let probe = || async {
        let output = dsh_rs(root)
            .env_remove("DEEPSEEK_API_KEY")
            .env("DSH_HOME", &home)
            .args([
                "mcp",
                "probe",
                "fixture",
                "--config",
                config.to_str().unwrap(),
                "--max-pages",
                "1",
            ])
            .kill_on_drop(true)
            .output()
            .await
            .unwrap();
        let report: Value = serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
            panic!(
                "probe returned invalid JSON: {error}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        });
        for bytes in [&output.stdout, &output.stderr] {
            let text = String::from_utf8_lossy(bytes);
            assert!(!text.contains(ACCESS) && !text.contains(REFRESH));
        }
        (output.status.success(), report)
    };
    let (success, missing_grant) = probe().await;
    assert!(!success && missing_grant["ok"] == false);
    assert_eq!(missing_grant["stage"], "connect");
    assert!(
        missing_grant["message"]
            .as_str()
            .unwrap()
            .contains("authorization: missing")
    );
    assert_eq!(missing_grant["closeConfirmed"], true);

    let (main, url) = start_authorization(root, &home, &config).await;
    let (competing, competing_url) = start_authorization(root, &home, &config).await;
    assert!(!credentials.exists());
    let scope = if dynamic { "tools call" } else { "configured" };
    let (mut callback, state) = browser_callback(&issuer, &url, scope);
    let (mut competing_callback, competing_state) =
        browser_callback(&issuer, &competing_url, scope);
    let browser = reqwest::Client::builder().no_proxy().build().unwrap();
    for (key, value) in [
        ("state", "wrong-state"),
        ("iss", "wrong-issuer"),
        ("state", &state),
    ] {
        let mut bad = callback.clone();
        match (key, value == state) {
            ("iss", _) => {
                bad.query_pairs_mut().clear().extend_pairs([
                    ("iss", value),
                    ("state", &state),
                    ("code", CODE),
                ]);
            }
            ("state", true) => {
                bad.query_pairs_mut()
                    .extend_pairs([("state", &state), ("state", &state)]);
            }
            _ => {
                bad.query_pairs_mut().append_pair("state", value);
            }
        }
        assert_eq!(
            browser.get(bad).send().await.unwrap().status(),
            StatusCode::BAD_REQUEST
        );
    }
    assert!(!credentials.exists());
    callback.query_pairs_mut().append_pair("state", &state);
    assert_eq!(
        browser
            .head(callback.clone())
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::METHOD_NOT_ALLOWED
    );
    let received = browser.get(callback).send().await.unwrap();
    assert_eq!(received.status(), StatusCode::OK);
    assert_eq!(received.headers()["cache-control"], "no-store");
    assert!(!received.text().await.unwrap().contains(CODE));
    let output = main.wait_with_output().await.unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("Saved authorization for fixture"));
    let saved = std::fs::read_to_string(&credentials).unwrap();
    assert!(saved.contains(ACCESS) && saved.contains(REFRESH) && !saved.contains(CODE));

    competing_callback
        .query_pairs_mut()
        .append_pair("state", &competing_state);
    assert_eq!(
        browser
            .get(competing_callback)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    let output = competing.wait_with_output().await.unwrap();
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("changed while this attempt was open")
    );
    assert_eq!(std::fs::read_to_string(&credentials).unwrap(), saved);
    assert_eq!(
        issuer.registrations.lock().unwrap().len(),
        if dynamic { 2 } else { 0 }
    );
    assert_eq!(
        issuer.pending.lock().unwrap().len(),
        1,
        "stale attempt did not exchange its code"
    );

    let (success, report) = probe().await;
    assert!(success && report["ok"] == true);
    assert_eq!(report["serverInfo"]["name"], "oauth-fixture");
    assert_eq!(report["toolNames"], json!(["ping"]));
    assert_eq!(report["truncated"], false);
    assert_eq!(report["closeConfirmed"], true);
    assert!(!root.join("sessions").exists());
    assert!(mock.recorded().is_empty());
    assert_eq!(std::fs::read_to_string(&credentials).unwrap(), saved);

    let output = dsh_rs(root)
        .env("DSH_HOME", &home)
        .args([
            "--profile",
            "headless",
            "--config",
            config.to_str().unwrap(),
            "--json",
            "Ping.",
        ])
        .kill_on_drop(true)
        .output()
        .await
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(stdout.contains("FRESH_MCP_GRANT_OK"));
    let messages = mock.recorded();
    assert_eq!(messages.len(), 2);
    let result = messages[1].1.to_string();
    assert!(result.contains("authorized ping [redacted] [redacted]"));
    for text in [&*stdout, &*stderr, result.as_str()] {
        assert!(!text.contains(ACCESS) && !text.contains(REFRESH));
    }
    resource_task.abort();
    issuer_task.abort();
}

#[tokio::test]
async fn fresh_code_grant_mounts_and_stale_authorization_cannot_replace_it() {
    tokio::time::timeout(SCENARIO_TIMEOUT, async {
        scenario(true).await;
        scenario(false).await;
    })
    .await
    .unwrap();
}
