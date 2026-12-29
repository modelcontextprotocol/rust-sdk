//! Demo authorization server for MCP, using Client ID Metadata Documents.
//!
//! This example is for learning and local testing only. It is not meant to run
//! as a real authorization server. The login is a single fixed user and
//! password, shown on the login page. Everything is kept in memory, there are
//! no refresh tokens, the `resource` parameter (RFC 8707) is ignored, and the
//! client metadata document is fetched without a timeout, size limit or block
//! on private addresses. Read it to see how a client metadata document is
//! used, then use a maintained OAuth server.
//!
//! It does check what an authorization code flow needs: the redirect URI
//! against the client metadata, PKCE (`S256`), and a code that works once and
//! only for the client and redirect URI it was issued for. `/mcp` needs a
//! bearer token issued by this server. Unused authorization codes and all
//! access tokens remain in memory until restart, even after expiry.

use std::{
    collections::HashMap,
    net::SocketAddr,
    sync::Arc,
    time::{Duration, SystemTime},
};

use anyhow::Result;
use axum::{
    Json, Router,
    body::Body,
    extract::{Form, Query, State},
    http::{Request, StatusCode, header},
    middleware::{self, Next},
    response::{Html, IntoResponse, Redirect, Response},
    routing::{get, post},
};
use base64::{Engine, prelude::BASE64_URL_SAFE_NO_PAD};
use rand::{RngExt, distr::Alphanumeric};
use rmcp::transport::{
    StreamableHttpServerConfig,
    streamable_http_server::{session::local::LocalSessionManager, tower::StreamableHttpService},
};
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::sync::RwLock;
use tower_http::cors::{Any, CorsLayer};
use tracing::{error, info};
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};
use url::Url;

// Import Counter tool for MCP service
mod common;
use common::counter::Counter;

const BIND_ADDRESS: &str = "127.0.0.1:3000";

/// In-memory authorization code record
#[derive(Clone, Debug)]
struct AuthCodeRecord {
    client_id: String,
    redirect_uri: String,
    // PKCE challenge (S256) from the authorization request
    code_challenge: String,
    expires_at: SystemTime,
}

#[derive(Clone)]
struct AppState {
    auth_codes: Arc<RwLock<HashMap<String, AuthCodeRecord>>>,
    // issued access tokens and when they expire
    access_tokens: Arc<RwLock<HashMap<String, SystemTime>>>,
}

impl AppState {
    fn new() -> Self {
        Self {
            auth_codes: Arc::new(RwLock::new(HashMap::new())),
            access_tokens: Arc::new(RwLock::new(HashMap::new())),
        }
    }
}

fn issuer() -> String {
    std::env::var("CIMD_ISSUER").unwrap_or_else(|_| format!("http://{}", BIND_ADDRESS))
}

/// Where clients find the protected resource metadata (RFC 9728).
const RESOURCE_METADATA_PATH: &str = "/.well-known/oauth-protected-resource/mcp";

/// A PKCE code verifier is 43 to 128 characters from the unreserved set
/// (RFC 7636 section 4.1).
fn is_valid_code_verifier(verifier: &str) -> bool {
    (43..=128).contains(&verifier.len())
        && verifier
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~'))
}

/// The PKCE S256 challenge for a verifier (RFC 7636 section 4.2).
fn pkce_s256_challenge(verifier: &str) -> String {
    BASE64_URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

/// Escape text that goes into an HTML page or attribute.
fn html_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

fn generate_authorization_code() -> String {
    rand::rng()
        .sample_iter(&Alphanumeric)
        .take(32)
        .map(char::from)
        .collect()
}

fn generate_access_token() -> String {
    rand::rng()
        .sample_iter(&Alphanumeric)
        .take(32)
        .map(char::from)
        .collect()
}

/// Validate that the client_id is a URL that meets CIMD mandatory requirements.
/// Mirrors the JS validateClientIdUrl helper.
fn validate_client_id_url(raw: &str) -> Result<String, String> {
    let url = Url::parse(raw)
        .map_err(|_| "invalid_client_id: client_id must be a valid URL".to_string())?;

    // MUST have https scheme
    if url.scheme() != "https" {
        return Err("invalid_client_id: client_id URL MUST use https scheme".to_string());
    }

    // MUST contain a path component (cannot be empty or just "/")
    let path = url.path();
    if path.is_empty() || path == "/" {
        return Err("invalid_client_id: client_id URL MUST contain a path component".to_string());
    }

    // MUST NOT contain single-dot or double-dot path segments
    if path.split('/').any(|s| s == "." || s == "..") {
        return Err(
            "invalid_client_id: client_id URL MUST NOT contain single-dot or double-dot path segments"
                .to_string(),
        );
    }

    // MUST NOT contain a fragment component
    if url.fragment().is_some() {
        return Err(
            "invalid_client_id: client_id URL MUST NOT contain a fragment component".to_string(),
        );
    }

    // MUST NOT contain a username or password
    if !url.username().is_empty() || url.password().is_some() {
        return Err(
            "invalid_client_id: client_id URL MUST NOT contain a username or password component"
                .to_string(),
        );
    }

    Ok(url.to_string())
}

/// Fetch and validate the client metadata document from the client_id URL.
/// Implements MUST / MUST NOT rules from CIMD section 4.1.
async fn fetch_and_validate_client_metadata(client_id_url: &str) -> Result<Value, String> {
    let client = reqwest::Client::new();
    let res = client
        .get(client_id_url)
        .header(
            reqwest::header::ACCEPT,
            "application/json, application/*+json",
        )
        .send()
        .await
        .map_err(|_| "invalid_client: failed to fetch client metadata document".to_string())?;

    if !res.status().is_success() {
        return Err("invalid_client: failed to fetch client metadata document".to_string());
    }

    let json: Value = res
        .json()
        .await
        .map_err(|_| "invalid_client: client metadata document is not valid JSON".to_string())?;

    if !json.is_object() {
        return Err("invalid_client: client metadata document must be a JSON object".to_string());
    }

    // MUST contain a client_id property equal to the URL of the document
    let client_id_value = json.get("client_id").ok_or_else(|| {
        "invalid_client: client metadata document MUST contain client_id".to_string()
    })?;
    if client_id_value != client_id_url {
        return Err(
            "invalid_client: client_id property in metadata document MUST match the document URL"
                .to_string(),
        );
    }

    // token_endpoint_auth_method MUST NOT be any shared secret based method
    if let Some(method) = json.get("token_endpoint_auth_method")
        && let Some(method_str) = method.as_str()
    {
        let forbidden = [
            "client_secret_post",
            "client_secret_basic",
            "client_secret_jwt",
        ];
        if forbidden.contains(&method_str) || method_str.starts_with("client_secret_") {
            return Err("invalid_client: token_endpoint_auth_method MUST NOT be a shared secret based method".to_string());
        }
    }

    // client_secret and client_secret_expires_at MUST NOT be used
    if json.get("client_secret").is_some() {
        return Err(
            "invalid_client: client_secret MUST NOT be present in client metadata".to_string(),
        );
    }
    if json.get("client_secret_expires_at").is_some() {
        return Err(
            "invalid_client: client_secret_expires_at MUST NOT be present in client metadata"
                .to_string(),
        );
    }

    Ok(json)
}

/// Validate redirect_uri against metadata.redirect_uris (exact match).
fn validate_redirect_uri(requested_redirect_uri: &str, metadata: &Value) -> Result<(), String> {
    let redirect_uris = metadata.get("redirect_uris").ok_or_else(|| {
        "invalid_client: client metadata must include redirect_uris array".to_string()
    })?;

    let arr = redirect_uris
        .as_array()
        .ok_or_else(|| "invalid_client: redirect_uris must be an array".to_string())?;

    let requested = requested_redirect_uri.to_string();
    let found = arr.iter().any(|u| u.as_str() == Some(&requested));

    if !found {
        return Err(
            "invalid_request: redirect_uri MUST exactly match one of the registered redirect_uris"
                .to_string(),
        );
    }

    Ok(())
}

/// Minimal Authorization Server Metadata with CIMD support.
async fn oauth_metadata() -> impl IntoResponse {
    let issuer = issuer();

    let body = serde_json::json!({
        "issuer": issuer,
        "authorization_endpoint": format!("{}/authorize", issuer),
        "token_endpoint": format!("{}/token", issuer),
        "response_types_supported": ["code"],
        "code_challenge_methods_supported": ["S256"],
        "client_id_metadata_document_supported": true,
    });

    Json(body)
}

/// Protected resource metadata (RFC 9728), so a client that gets a 401 from
/// `/mcp` can find this authorization server.
async fn oauth_protected_resource() -> impl IntoResponse {
    let issuer = issuer();
    Json(serde_json::json!({
        "resource": format!("{}/mcp", issuer),
        "authorization_servers": [issuer],
        "bearer_methods_supported": ["header"],
    }))
}

/// The token of an `Authorization: Bearer <token>` header. The scheme name is
/// case-insensitive (RFC 9110 section 11.1). The token itself is not.
fn bearer_token(authorization: &str) -> Option<&str> {
    let (scheme, token) = authorization.split_once(' ')?;
    let token = token.trim_start();
    (scheme.eq_ignore_ascii_case("bearer") && !token.is_empty()).then_some(token)
}

/// Require a bearer token that this server issued and that has not expired.
async fn require_token(
    State(state): State<AppState>,
    request: Request<Body>,
    next: Next,
) -> Response {
    let token = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(bearer_token);

    let valid = match token {
        Some(token) => {
            let tokens = state.access_tokens.read().await;
            matches!(tokens.get(token), Some(expires_at) if SystemTime::now() <= *expires_at)
        }
        None => false,
    };
    if valid {
        return next.run(request).await;
    }

    let challenge = format!(
        r#"Bearer resource_metadata="{}{}""#,
        issuer(),
        RESOURCE_METADATA_PATH
    );
    (
        StatusCode::UNAUTHORIZED,
        [(header::WWW_AUTHENTICATE, challenge)],
    )
        .into_response()
}

#[derive(Debug, Deserialize)]
struct AuthorizeQuery {
    client_id: Option<String>,
    redirect_uri: Option<String>,
    response_type: Option<String>,
    state: Option<String>,
    scope: Option<String>,
    code_challenge: Option<String>,
    code_challenge_method: Option<String>,
}

#[derive(Debug, Deserialize)]
struct LoginForm {
    username: Option<String>,
    password: Option<String>,
    // OAuth params come from hidden form fields
    client_id: Option<String>,
    redirect_uri: Option<String>,
    response_type: Option<String>,
    state: Option<String>,
    scope: Option<String>,
    code_challenge: Option<String>,
    code_challenge_method: Option<String>,
}

fn render_login_form(params: &AuthorizeQuery, error: Option<&str>) -> Html<String> {
    let hidden_fields = [
        ("client_id", params.client_id.as_deref().unwrap_or_default()),
        (
            "redirect_uri",
            params.redirect_uri.as_deref().unwrap_or_default(),
        ),
        (
            "response_type",
            params.response_type.as_deref().unwrap_or_default(),
        ),
        ("state", params.state.as_deref().unwrap_or_default()),
        ("scope", params.scope.as_deref().unwrap_or_default()),
        (
            "code_challenge",
            params.code_challenge.as_deref().unwrap_or_default(),
        ),
        (
            "code_challenge_method",
            params.code_challenge_method.as_deref().unwrap_or_default(),
        ),
    ]
    .iter()
    .map(|(k, v)| {
        format!(
            r#"<input type="hidden" name="{k}" value="{}">"#,
            html_escape(v)
        )
    })
    .collect::<Vec<_>>()
    .join("\n      ");

    let error_html = error
        .map(|e| format!(r#"<div class="error">{}</div>"#, html_escape(e)))
        .unwrap_or_default();

    let html = format!(
        r#"<!doctype html>
<html>
  <head>
    <meta charset="utf-8" />
    <title>OAuth Login - CIMD Server</title>
    <style>
      body {{ font-family: sans-serif; max-width: 400px; margin: 50px auto; padding: 20px; }}
      form {{ border: 1px solid #ddd; padding: 20px; border-radius: 8px; }}
      input {{ width: 100%; padding: 8px; margin: 8px 0; box-sizing: border-box; }}
      button {{ background: #007bff; color: white; padding: 10px 20px; border: none; border-radius: 4px; cursor: pointer; width: 100%; }}
      button:hover {{ background: #0056b3; }}
      .error {{ color: red; margin-bottom: 10px; }}
    </style>
  </head>
  <body>
    <h1>OAuth Login</h1>
    {error_html}
    <form method="POST" action="/authorize">
      {hidden_fields}
      <label>Username:</label>
      <input type="text" name="username" required autofocus>
      <label>Password:</label>
      <input type="password" name="password" required>
      <button type="submit">Login</button>
    </form>
    <p style="font-size: 0.9em; color: #666; margin-top: 20px;">
      Demo credentials: <strong>admin</strong> / <strong>admin</strong>
    </p>
  </body>
</html>
"#
    );

    Html(html)
}

async fn authorize_get(Query(params): Query<AuthorizeQuery>) -> impl IntoResponse {
    render_login_form(&params, None)
}

async fn authorize_post(
    State(state): State<AppState>,
    Form(form): Form<LoginForm>,
) -> impl IntoResponse {
    // Convert LoginForm (which includes OAuth params from hidden fields) to AuthorizeQuery
    let params = AuthorizeQuery {
        client_id: form.client_id.clone(),
        redirect_uri: form.redirect_uri.clone(),
        response_type: form.response_type.clone(),
        state: form.state.clone(),
        scope: form.scope.clone(),
        code_challenge: form.code_challenge.clone(),
        code_challenge_method: form.code_challenge_method.clone(),
    };

    match handle_authorize(&state, &params, &form).await {
        Ok(redirect_response) => redirect_response,
        Err(error_response) => error_response,
    }
}

async fn handle_authorize(
    state: &AppState,
    params: &AuthorizeQuery,
    form: &LoginForm,
) -> Result<Response, Response> {
    let client_id_raw = params
        .client_id
        .as_deref()
        .ok_or_else(|| bad_request("invalid_request: client_id is required"))?;
    let redirect_uri = params
        .redirect_uri
        .as_deref()
        .ok_or_else(|| bad_request("invalid_request: redirect_uri is required"))?;
    let response_type = params
        .response_type
        .as_deref()
        .ok_or_else(|| bad_request("invalid_request: response_type is required"))?;

    if response_type != "code" {
        return Err(bad_request(
            "unsupported_response_type: only response_type=code is supported",
        ));
    }

    let client_id_url = validate_client_id_url(client_id_raw).map_err(|e| bad_request(&e))?;

    // Without credentials, show the login form. Check the login before
    // fetching the client's metadata document, so an unauthenticated request
    // cannot make this server fetch a URL.
    let (Some(username), Some(password)) = (&form.username, &form.password) else {
        return Err(render_login_form(params, None).into_response());
    };
    if username != "admin" || password != "admin" {
        let html = render_login_form(params, Some("Invalid username or password"));
        return Err(html.into_response());
    }

    let metadata = fetch_and_validate_client_metadata(&client_id_url)
        .await
        .map_err(|e| bad_request(&e))?;
    complete_authorization(state, params, redirect_uri, &metadata).await
}

/// The part of the authorization step after the client metadata document is
/// fetched. The code is bound to `client_id` as the client sent it, because the
/// client sends the same string to the token endpoint. A client id with an
/// uppercase host or an explicit default port has a different normalized form.
async fn complete_authorization(
    state: &AppState,
    params: &AuthorizeQuery,
    redirect_uri: &str,
    metadata: &Value,
) -> Result<Response, Response> {
    // `handle_authorize` has checked that the request names a client id.
    let client_id = params.client_id.as_deref().unwrap_or_default();
    validate_redirect_uri(redirect_uri, metadata).map_err(|e| bad_request(&e))?;

    let mut url = Url::parse(redirect_uri)
        .map_err(|_| bad_request("invalid_request: redirect_uri is invalid"))?;

    // PKCE is required, and only S256 is supported (see the server metadata).
    // The redirect URI is valid here, so the error goes back to the client
    // (RFC 7636 section 4.4.1).
    let code_challenge = params.code_challenge.clone().unwrap_or_default();
    if code_challenge.is_empty() || params.code_challenge_method.as_deref() != Some("S256") {
        {
            let mut query = url.query_pairs_mut();
            query.append_pair("error", "invalid_request");
            query.append_pair(
                "error_description",
                "code_challenge with code_challenge_method=S256 is required",
            );
            if let Some(state_param) = &params.state {
                query.append_pair("state", state_param);
            }
        }
        return Ok(Redirect::to(url.as_str()).into_response());
    }

    // Login successful - generate authorization code and redirect
    let code = generate_authorization_code();
    let expires_at = SystemTime::now() + Duration::from_secs(10 * 60);

    {
        let mut codes = state.auth_codes.write().await;
        codes.insert(
            code.clone(),
            AuthCodeRecord {
                client_id: client_id.to_string(),
                redirect_uri: redirect_uri.to_string(),
                code_challenge,
                expires_at,
            },
        );
    }

    url.query_pairs_mut().append_pair("code", &code);
    if let Some(state_param) = &params.state {
        url.query_pairs_mut().append_pair("state", state_param);
    }

    Ok(Redirect::to(url.as_str()).into_response())
}

fn bad_request(message: &str) -> Response {
    let body = serde_json::json!({
        "error": "invalid_request",
        "error_description": message,
    });
    (StatusCode::BAD_REQUEST, Json(body)).into_response()
}

#[derive(Debug, Deserialize)]
struct TokenRequest {
    grant_type: Option<String>,
    code: Option<String>,
    client_id: Option<String>,
    redirect_uri: Option<String>,
    code_verifier: Option<String>,
}

fn invalid_grant(message: &str) -> Response {
    let body = serde_json::json!({
        "error": "invalid_grant",
        "error_description": message,
    });
    (StatusCode::BAD_REQUEST, Json(body)).into_response()
}

async fn token(State(state): State<AppState>, Form(form): Form<TokenRequest>) -> impl IntoResponse {
    if form.grant_type.as_deref() != Some("authorization_code") {
        let body = serde_json::json!({
            "error": "unsupported_grant_type",
            "error_description": "Only authorization_code is supported in this demo",
        });
        return (StatusCode::BAD_REQUEST, Json(body)).into_response();
    }

    let code = match &form.code {
        Some(c) => c.clone(),
        None => {
            let body = serde_json::json!({
                "error": "invalid_request",
                "error_description": "Authorization code is required",
            });
            return (StatusCode::BAD_REQUEST, Json(body)).into_response();
        }
    };

    // `client_id` is required (RFC 6749 section 4.1.3). A request without it is
    // malformed, so it does not spend the code.
    if form.client_id.as_deref().unwrap_or_default().is_empty() {
        let body = serde_json::json!({
            "error": "invalid_request",
            "error_description": "client_id is required",
        });
        return (StatusCode::BAD_REQUEST, Json(body)).into_response();
    }

    let record_opt = {
        let mut codes = state.auth_codes.write().await;
        codes.remove(&code)
    };

    let record = match record_opt {
        Some(r) => r,
        None => {
            let body = serde_json::json!({
                "error": "invalid_grant",
                "error_description": "Invalid authorization code",
            });
            return (StatusCode::BAD_REQUEST, Json(body)).into_response();
        }
    };

    if SystemTime::now() > record.expires_at {
        let body = serde_json::json!({
            "error": "invalid_grant",
            "error_description": "Authorization code has expired",
        });
        return (StatusCode::BAD_REQUEST, Json(body)).into_response();
    }

    // The code must be redeemed by the client it was issued to. OAuth 2.1
    // clients do not send a redirect URI here, but one that is sent must match
    // the authorization request. An empty value counts as not sent (RFC 6749
    // section 3.2).
    if form.client_id.as_deref() != Some(record.client_id.as_str())
        || form
            .redirect_uri
            .as_deref()
            .is_some_and(|uri| !uri.is_empty() && uri != record.redirect_uri)
    {
        return invalid_grant("Authorization code was not issued to this client and redirect_uri");
    }

    // PKCE (RFC 7636 section 4.6): the verifier must match the challenge from
    // the authorization request.
    let verifier = form.code_verifier.as_deref().unwrap_or_default();
    if !is_valid_code_verifier(verifier) || pkce_s256_challenge(verifier) != record.code_challenge {
        return invalid_grant("code_verifier does not match the code_challenge");
    }

    let access_token = generate_access_token();
    state.access_tokens.write().await.insert(
        access_token.clone(),
        SystemTime::now() + Duration::from_secs(3600),
    );
    let body = serde_json::json!({
        "access_token": access_token,
        "token_type": "Bearer",
        "expires_in": 3600,
    });

    Json(body).into_response()
}

async fn index() -> Html<&'static str> {
    Html(
        "<html><body><h1>CIMD OAuth + MCP Server</h1><p>This server supports Client ID Metadata Documents (SEP-991) and exposes an MCP endpoint at <code>/mcp</code>.</p></body></html>",
    )
}

/// The whole server: the OAuth endpoints, and `/mcp` behind the token check.
fn build_app(state: AppState) -> Router {
    // Create streamable HTTP service for MCP
    let mcp_service: StreamableHttpService<Counter, LocalSessionManager> =
        StreamableHttpService::new(
            || Ok(Counter::new()),
            LocalSessionManager::default().into(),
            StreamableHttpServerConfig::default(),
        );

    // `/mcp` needs a bearer token. `route_layer` keeps the check off unmatched
    // paths, which should 404 instead of 401.
    let protected_mcp_router = Router::new()
        .route_service("/mcp", mcp_service)
        .route_layer(middleware::from_fn_with_state(state.clone(), require_token));

    let cors_layer = CorsLayer::new()
        .allow_origin(Any)
        .allow_methods(Any)
        .allow_headers(Any);

    Router::new()
        .route("/", get(index))
        .route(
            "/.well-known/oauth-authorization-server",
            get(oauth_metadata),
        )
        .route("/authorize", get(authorize_get).post(authorize_post))
        .route("/token", post(token).layer(cors_layer.clone()))
        .route(RESOURCE_METADATA_PATH, get(oauth_protected_resource))
        .merge(protected_mcp_router)
        .with_state(state)
}

#[tokio::main]
async fn main() -> Result<()> {
    // Initialize logging
    tracing_subscriber::registry()
        .with(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "debug".to_string().into()),
        )
        .with(tracing_subscriber::fmt::layer())
        .init();

    let app = build_app(AppState::new());

    let addr = BIND_ADDRESS.parse::<SocketAddr>()?;
    let listener = tokio::net::TcpListener::bind(addr).await?;
    info!("CIMD OAuth server listening on http://{}", addr);

    if let Err(e) = axum::serve(listener, app).await {
        error!("server error: {}", e);
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const REDIRECT: &str = "http://localhost:8080/callback";
    const CLIENT: &str = "https://app.example.com/client.json";
    // RFC 7636 appendix B
    const VERIFIER: &str = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
    const CHALLENGE: &str = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";

    #[test]
    fn pkce_challenge_matches_rfc_7636_example() {
        assert_eq!(pkce_s256_challenge(VERIFIER), CHALLENGE);
    }

    #[test]
    fn bearer_scheme_is_case_insensitive_and_needs_a_token() {
        assert_eq!(bearer_token("Bearer abc"), Some("abc"));
        assert_eq!(bearer_token("bearer abc"), Some("abc"));
        assert_eq!(bearer_token("BEARER abc"), Some("abc"));
        assert_eq!(bearer_token("Bearer   abc"), Some("abc"));
        // the token keeps its case
        assert_eq!(bearer_token("bearer AbC"), Some("AbC"));
        for bad in ["Bearer", "Bearer ", "Basic abc", "Bearerx abc", "abc", ""] {
            assert_eq!(bearer_token(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn code_verifier_must_use_the_rfc_7636_length_and_characters() {
        assert!(is_valid_code_verifier(VERIFIER));
        assert!(!is_valid_code_verifier(&"a".repeat(42)));
        assert!(is_valid_code_verifier(&"a".repeat(128)));
        assert!(!is_valid_code_verifier(&"a".repeat(129)));
        assert!(!is_valid_code_verifier(&format!("{}!", "a".repeat(50))));
        assert!(!is_valid_code_verifier(&format!("{} ", "a".repeat(50))));
    }

    #[test]
    fn login_page_escapes_what_the_client_sends() {
        let attack = r#""><script>x</script>"#;
        let params = AuthorizeQuery {
            client_id: Some(attack.into()),
            redirect_uri: Some(attack.into()),
            response_type: Some(attack.into()),
            state: Some(attack.into()),
            scope: Some(attack.into()),
            code_challenge: Some(attack.into()),
            code_challenge_method: Some(attack.into()),
        };
        let page = render_login_form(&params, Some(attack)).0;
        assert!(!page.contains("<script>x"));
        assert!(page.contains("&quot;&gt;&lt;script&gt;x&lt;/script&gt;"));
    }

    // Serve the real app (as `main` builds it) on a free local port.
    async fn serve_app(state: AppState) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = build_app(state);
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn mcp_needs_a_valid_unexpired_token() {
        let state = AppState::new();
        state.access_tokens.write().await.insert(
            "good".to_string(),
            SystemTime::now() + Duration::from_secs(60),
        );
        state.access_tokens.write().await.insert(
            "old".to_string(),
            SystemTime::now() - Duration::from_secs(1),
        );
        let base = serve_app(state).await;
        let client = reqwest::Client::new();
        let post_mcp = |authorization: Option<&'static str>| {
            let mut request = client.post(format!("{base}/mcp"));
            if let Some(value) = authorization {
                request = request.header("authorization", value);
            }
            request.send()
        };

        // The challenge points to the protected resource metadata (RFC 9728).
        let response = post_mcp(None).await.unwrap();
        assert_eq!(response.status().as_u16(), 401);
        let challenge = response
            .headers()
            .get("www-authenticate")
            .unwrap()
            .to_str()
            .unwrap();
        assert_eq!(
            challenge,
            format!(
                r#"Bearer resource_metadata="{}/.well-known/oauth-protected-resource/mcp""#,
                issuer()
            )
        );

        for bad in ["Bearer nope", "Bearer old", "Basic Z29vZDo=", "good"] {
            assert_eq!(post_mcp(Some(bad)).await.unwrap().status().as_u16(), 401);
        }
        // a valid token reaches the MCP service: an initialize request works,
        // whatever the case of the scheme name
        for authorization in ["Bearer good", "bearer good", "BEARER good"] {
            let response = client
                .post(format!("{base}/mcp"))
                .header("authorization", authorization)
                .header("accept", "application/json, text/event-stream")
                .header("content-type", "application/json")
                .body(
                    r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"test","version":"0"}}}"#,
                )
                .send()
                .await
                .unwrap();
            assert_eq!(response.status().as_u16(), 200, "{authorization}");
            assert!(response.headers().contains_key("mcp-session-id"));
        }

        // the metadata the challenge points to is served, without a token
        let response = client
            .get(format!("{base}/.well-known/oauth-protected-resource/mcp"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), 200);

        // an unmatched path is a 404, not a 401
        let response = client.get(format!("{base}/nope")).send().await.unwrap();
        assert_eq!(response.status().as_u16(), 404);
    }

    async fn state_with_code() -> AppState {
        let state = AppState::new();
        state.auth_codes.write().await.insert(
            "code-1".to_string(),
            AuthCodeRecord {
                client_id: CLIENT.to_string(),
                redirect_uri: REDIRECT.to_string(),
                code_challenge: CHALLENGE.to_string(),
                expires_at: SystemTime::now() + Duration::from_secs(60),
            },
        );
        state
    }

    async fn redeem(
        state: &AppState,
        client_id: &str,
        redirect_uri: Option<&str>,
        verifier: Option<&str>,
    ) -> StatusCode {
        redeem_with(state, Some(client_id), redirect_uri, verifier)
            .await
            .0
    }

    // Returns the status and the `error` field of the response body.
    async fn redeem_with(
        state: &AppState,
        client_id: Option<&str>,
        redirect_uri: Option<&str>,
        verifier: Option<&str>,
    ) -> (StatusCode, String) {
        let form = TokenRequest {
            grant_type: Some("authorization_code".into()),
            code: Some("code-1".into()),
            client_id: client_id.map(Into::into),
            redirect_uri: redirect_uri.map(Into::into),
            code_verifier: verifier.map(Into::into),
        };
        let response = token(State(state.clone()), Form(form))
            .await
            .into_response();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or_default();
        let error = json["error"].as_str().unwrap_or_default().to_string();
        (status, error)
    }

    #[tokio::test]
    async fn code_is_redeemed_once_and_the_token_is_stored() {
        let state = state_with_code().await;
        assert_eq!(
            redeem(&state, CLIENT, Some(REDIRECT), Some(VERIFIER)).await,
            StatusCode::OK
        );
        assert_eq!(state.access_tokens.read().await.len(), 1);
        assert_eq!(
            redeem(&state, CLIENT, Some(REDIRECT), Some(VERIFIER)).await,
            StatusCode::BAD_REQUEST
        );
    }

    #[tokio::test]
    async fn wrong_verifier_client_or_redirect_is_refused() {
        let wrong_verifier = "a".repeat(60);
        let cases = [
            (CLIENT, Some(REDIRECT), None),
            (CLIENT, Some(REDIRECT), Some("too-short")),
            (CLIENT, Some(REDIRECT), Some(wrong_verifier.as_str())),
            (
                "https://evil.example.com/client.json",
                Some(REDIRECT),
                Some(VERIFIER),
            ),
            (CLIENT, Some("http://localhost:8080/other"), Some(VERIFIER)),
        ];
        for (client_id, redirect_uri, verifier) in cases {
            let state = state_with_code().await;
            assert_eq!(
                redeem_with(&state, Some(client_id), redirect_uri, verifier).await,
                (StatusCode::BAD_REQUEST, "invalid_grant".to_string())
            );
            assert!(state.access_tokens.read().await.is_empty());
            // the failed attempt used the code up
            assert_eq!(
                redeem(&state, CLIENT, Some(REDIRECT), Some(VERIFIER)).await,
                StatusCode::BAD_REQUEST
            );
        }
    }
    #[tokio::test]
    async fn redirect_uri_may_be_left_out() {
        let state = state_with_code().await;
        assert_eq!(
            redeem(&state, CLIENT, None, Some(VERIFIER)).await,
            StatusCode::OK
        );
        // an empty value counts as left out
        let state = state_with_code().await;
        assert_eq!(
            redeem(&state, CLIENT, Some(""), Some(VERIFIER)).await,
            StatusCode::OK
        );
    }

    #[tokio::test]
    async fn wrong_password_is_refused_before_the_metadata_fetch() {
        // The client id points at a local listener that drops every
        // connection, so any fetch of the metadata document is counted.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client_id = format!("https://{}/client.json", listener.local_addr().unwrap());
        let connections = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = connections.clone();
        let acceptor = tokio::spawn(async move {
            while listener.accept().await.is_ok() {
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        });
        let form = LoginForm {
            username: Some("admin".into()),
            password: Some("wrong".into()),
            client_id: Some(client_id),
            redirect_uri: Some(REDIRECT.into()),
            response_type: Some("code".into()),
            state: None,
            scope: None,
            code_challenge: Some(CHALLENGE.into()),
            code_challenge_method: Some("S256".into()),
        };
        let response = authorize_post(State(AppState::new()), Form(form))
            .await
            .into_response();
        // The login page is a 200. A failed metadata fetch would be a 400.
        assert_eq!(response.status(), StatusCode::OK);
        tokio::time::sleep(Duration::from_millis(100)).await;
        acceptor.abort();
        assert_eq!(
            connections.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "the metadata document was fetched"
        );
    }

    #[tokio::test]
    async fn expired_code_is_refused() {
        let state = state_with_code().await;
        state
            .auth_codes
            .write()
            .await
            .get_mut("code-1")
            .unwrap()
            .expires_at = SystemTime::now() - Duration::from_secs(1);
        assert_eq!(
            redeem_with(&state, Some(CLIENT), Some(REDIRECT), Some(VERIFIER)).await,
            (StatusCode::BAD_REQUEST, "invalid_grant".to_string())
        );
        assert!(state.access_tokens.read().await.is_empty());
    }

    #[tokio::test]
    async fn missing_client_id_is_invalid_request_and_keeps_the_code() {
        let state = state_with_code().await;
        for client_id in [None, Some("")] {
            assert_eq!(
                redeem_with(&state, client_id, Some(REDIRECT), Some(VERIFIER)).await,
                (StatusCode::BAD_REQUEST, "invalid_request".to_string())
            );
        }
        // the code was not spent
        assert_eq!(
            redeem(&state, CLIENT, Some(REDIRECT), Some(VERIFIER)).await,
            StatusCode::OK
        );
    }

    #[tokio::test]
    async fn verifier_must_have_the_rfc_7636_form_even_if_it_matches_the_challenge() {
        // a 10 character verifier that does match its own challenge
        let short = "short-code";
        let state = state_with_code().await;
        state
            .auth_codes
            .write()
            .await
            .get_mut("code-1")
            .unwrap()
            .code_challenge = pkce_s256_challenge(short);
        assert_eq!(
            redeem_with(&state, Some(CLIENT), Some(REDIRECT), Some(short)).await,
            (StatusCode::BAD_REQUEST, "invalid_grant".to_string())
        );
        assert!(state.access_tokens.read().await.is_empty());
    }

    #[tokio::test]
    async fn code_is_bound_to_the_client_id_as_the_client_sent_it() {
        // This id is not in normalized form: the host has capitals and the port
        // is the default one. Only the redirect URIs of the metadata matter here,
        // because the document is checked when it is fetched.
        let sent = "https://APP.example:443/client.json";
        let metadata = serde_json::json!({ "redirect_uris": [REDIRECT] });
        let params = AuthorizeQuery {
            client_id: Some(sent.into()),
            redirect_uri: Some(REDIRECT.into()),
            response_type: Some("code".into()),
            state: None,
            scope: None,
            code_challenge: Some(CHALLENGE.into()),
            code_challenge_method: Some("S256".into()),
        };
        let state = AppState::new();
        let response = complete_authorization(&state, &params, REDIRECT, &metadata)
            .await
            .unwrap();
        let location = response.headers()[header::LOCATION].to_str().unwrap();
        let code = Url::parse(location)
            .unwrap()
            .query_pairs()
            .find(|(key, _)| key == "code")
            .unwrap()
            .1
            .to_string();
        let form = TokenRequest {
            grant_type: Some("authorization_code".into()),
            code: Some(code),
            client_id: Some(sent.into()),
            redirect_uri: Some(REDIRECT.into()),
            code_verifier: Some(VERIFIER.into()),
        };
        let response = token(State(state.clone()), Form(form))
            .await
            .into_response();
        assert_eq!(response.status(), StatusCode::OK);
    }
}
