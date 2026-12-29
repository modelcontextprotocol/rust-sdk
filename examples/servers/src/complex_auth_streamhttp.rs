//! Demo OAuth 2.0 authorization server for an MCP server.
//!
//! This example is for learning and local testing only. It is not meant to run
//! as a real authorization server. It keeps everything in memory, does not
//! check client secrets, does not enforce access token expiry, ignores the
//! `resource` parameter (RFC 8707), and has no refresh grant (it returns a
//! refresh token value but rejects the refresh grant). Read it to see how the
//! pieces fit, then use a maintained OAuth server.
//!
//! It does check what an authorization code flow needs: the client and
//! redirect URI, PKCE (`S256`), and a code that works once, for ten minutes, and
//! only for the client and redirect URI of the authorization request. A consent
//! request also expires after ten minutes. The server keeps the
//! authorization request and the consent form carries only a one-time request
//! id, so the form cannot change the client, redirect URI or challenge. The
//! demo has no login, so the form is not tied to a browser session.
//! Abandoned consent requests, unused authorization codes and all access
//! tokens remain in memory until restart.

use std::{collections::HashMap, net::SocketAddr, sync::Arc};

use anyhow::Result;
use askama::Template;
use axum::{
    Json, Router,
    body::Body,
    extract::{Form, Query, State},
    http::{HeaderMap, Request, StatusCode, header},
    middleware::{self, Next},
    response::{Html, IntoResponse, Redirect, Response},
    routing::{get, post},
};
use base64::{
    Engine,
    prelude::{BASE64_STANDARD, BASE64_URL_SAFE_NO_PAD},
};
use rand::{RngExt, distr::Alphanumeric};
use rmcp::transport::{
    StreamableHttpServerConfig,
    auth::{AuthorizationMetadata, ClientRegistrationResponse, OAuthClientConfig},
    streamable_http_server::{session::local::LocalSessionManager, tower::StreamableHttpService},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::RwLock;
use tower_http::cors::{Any, CorsLayer};
use tracing::{debug, error, info, warn};
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};
use url::Url;
use uuid::Uuid;
// Import Counter tool for MCP service
mod common;
use common::counter::Counter;

const BIND_ADDRESS: &str = "127.0.0.1:3000";
// RFC 9728 path-suffixed location for the protected resource at `/mcp`.
const RESOURCE_METADATA_PATH: &str = "/.well-known/oauth-protected-resource/mcp";
const INDEX_HTML: &str = include_str!("html/mcp_oauth_index.html");
// How long an authorization request and an authorization code stay valid
// (RFC 6749 section 4.1.2 recommends at most 10 minutes for a code).
const REQUEST_LIFETIME_MINUTES: i64 = 10;

// Local registration request - only uses fields needed for this demo
#[derive(Debug, Deserialize)]
struct LocalClientRegistrationRequest {
    client_name: String,
    redirect_uris: Vec<String>,
}

// A easy way to manage MCP OAuth Store for managing tokens and sessions
#[derive(Clone, Debug)]
struct McpOAuthStore {
    clients: Arc<RwLock<HashMap<String, OAuthClientConfig>>>,
    auth_sessions: Arc<RwLock<HashMap<String, AuthSession>>>,
    pending_approvals: Arc<RwLock<HashMap<String, PendingApproval>>>,
    access_tokens: Arc<RwLock<HashMap<String, McpAccessToken>>>,
}

impl McpOAuthStore {
    fn new() -> Self {
        let mut clients = HashMap::new();
        clients.insert(
            "mcp-client".to_string(),
            OAuthClientConfig::new("mcp-client", "http://localhost:8080/callback")
                .with_client_secret("mcp-client-secret")
                .with_scopes(vec!["profile".to_string(), "email".to_string()]),
        );

        Self {
            clients: Arc::new(RwLock::new(clients)),
            auth_sessions: Arc::new(RwLock::new(HashMap::new())),
            pending_approvals: Arc::new(RwLock::new(HashMap::new())),
            access_tokens: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    async fn validate_client(
        &self,
        client_id: &str,
        redirect_uri: &str,
    ) -> Option<OAuthClientConfig> {
        let clients = self.clients.read().await;
        if let Some(client) = clients.get(client_id)
            && client.redirect_uri == redirect_uri
        {
            return Some(client.clone());
        }
        None
    }

    // Keep an authorization request until the user answers the consent form.
    // The form carries only the request id, which works once.
    async fn create_pending_approval(&self, pending: PendingApproval) -> String {
        let request_id = generate_random_string(32);
        self.pending_approvals
            .write()
            .await
            .insert(request_id.clone(), pending);
        request_id
    }

    async fn take_pending_approval(&self, request_id: &str) -> Option<PendingApproval> {
        let pending = self.pending_approvals.write().await.remove(request_id)?;
        let age = chrono::Utc::now() - pending.created_at;
        (age <= chrono::Duration::minutes(REQUEST_LIFETIME_MINUTES)).then_some(pending)
    }

    async fn create_auth_session(
        &self,
        client_id: String,
        redirect_uri: String,
        code_challenge: String,
        scope: Option<String>,
        state: Option<String>,
        session_id: String,
    ) -> String {
        let session = AuthSession {
            client_id,
            redirect_uri,
            code_challenge,
            scope,
            _state: state,
            created_at: chrono::Utc::now(),
            auth_token: None,
        };

        self.auth_sessions
            .write()
            .await
            .insert(session_id.clone(), session);
        session_id
    }

    async fn update_auth_session_token(
        &self,
        session_id: &str,
        token: AuthToken,
    ) -> Result<(), String> {
        let mut sessions = self.auth_sessions.write().await;
        if let Some(session) = sessions.get_mut(session_id) {
            session.auth_token = Some(token);
            Ok(())
        } else {
            Err("Session not found".to_string())
        }
    }

    // Remove a session when its code is used, so a code works once.
    async fn take_auth_session(&self, session_id: &str) -> Option<AuthSession> {
        self.auth_sessions.write().await.remove(session_id)
    }

    async fn create_mcp_token(&self, session: &AuthSession) -> Result<McpAccessToken, String> {
        if let Some(auth_token) = &session.auth_token {
            let access_token = format!("mcp-token-{}", Uuid::new_v4());
            let token = McpAccessToken {
                access_token: access_token.clone(),
                token_type: "Bearer".to_string(),
                expires_in: 3600,
                refresh_token: format!("mcp-refresh-{}", Uuid::new_v4()),
                scope: session.scope.clone(),
                auth_token: auth_token.clone(),
                client_id: session.client_id.clone(),
            };

            self.access_tokens
                .write()
                .await
                .insert(access_token.clone(), token.clone());
            Ok(token)
        } else {
            Err("No third-party token available for session".to_string())
        }
    }

    async fn validate_token(&self, token: &str) -> Option<McpAccessToken> {
        self.access_tokens.read().await.get(token).cloned()
    }
}

// a simple session record for auth session
#[derive(Clone, Debug)]
struct AuthSession {
    client_id: String,
    redirect_uri: String,
    // PKCE challenge (S256) from the authorization request
    code_challenge: String,
    scope: Option<String>,
    _state: Option<String>,
    created_at: chrono::DateTime<chrono::Utc>,
    auth_token: Option<AuthToken>,
}

// an authorization request waiting for the user's answer on the consent form
#[derive(Clone, Debug)]
struct PendingApproval {
    created_at: chrono::DateTime<chrono::Utc>,
    client_id: String,
    redirect_uri: String,
    scope: String,
    state: String,
    code_challenge: String,
}

// a simple token record for auth token
// not used oauth2 token for avoid include oauth2 crate in this example
#[derive(Clone, Debug, Serialize, Deserialize)]
struct AuthToken {
    access_token: String,
    token_type: String,
    expires_in: u64,
    refresh_token: String,
    scope: Option<String>,
}

// a simple token record for mcp token ,
// not used oauth2 token for avoid include oauth2 crate in this example
#[derive(Clone, Debug, Serialize)]
struct McpAccessToken {
    access_token: String,
    token_type: String,
    expires_in: u64,
    refresh_token: String,
    scope: Option<String>,
    auth_token: AuthToken,
    client_id: String,
}

#[derive(Debug, Deserialize)]
struct AuthorizeQuery {
    #[allow(dead_code)]
    response_type: String,
    client_id: String,
    redirect_uri: String,
    scope: Option<String>,
    state: Option<String>,
    code_challenge: Option<String>,
    code_challenge_method: Option<String>,
}

#[derive(Debug, Deserialize, Serialize)]
struct TokenRequest {
    grant_type: String,
    #[serde(default)]
    code: String,
    #[serde(default)]
    client_id: String,
    #[serde(default)]
    client_secret: String,
    #[serde(default)]
    redirect_uri: String,
    #[serde(default)]
    code_verifier: Option<String>,
    #[serde(default)]
    refresh_token: String,
}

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

/// A 400 in the OAuth error format.
fn oauth_error(error: &str, description: &str) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(serde_json::json!({
            "error": error,
            "error_description": description
        })),
    )
        .into_response()
}

/// Redirect back to the client's redirect URI. Parameters are URL-encoded.
/// Only call this with a redirect URI that was checked against the client.
fn redirect_to_client(redirect_uri: &str, params: &[(&str, &str)], state: &str) -> Response {
    let Ok(mut url) = Url::parse(redirect_uri) else {
        return oauth_error("invalid_request", "invalid redirect uri");
    };
    {
        let mut query = url.query_pairs_mut();
        for (key, value) in params {
            query.append_pair(key, value);
        }
        if !state.is_empty() {
            query.append_pair("state", state);
        }
    }
    Redirect::to(url.as_str()).into_response()
}

fn generate_random_string(length: usize) -> String {
    rand::rng()
        .sample_iter(&Alphanumeric)
        .take(length)
        .map(char::from)
        .collect()
}

// Root path handler
async fn index() -> Html<&'static str> {
    Html(INDEX_HTML)
}

#[derive(Template)]
#[template(path = "mcp_oauth_authorize.html")]
struct OAuthAuthorizeTemplate {
    client_id: String,
    request_id: String,
    scopes: String,
}

// Initial OAuth authorize endpoint
async fn oauth_authorize(
    Query(params): Query<AuthorizeQuery>,
    State(state): State<Arc<McpOAuthStore>>,
) -> impl IntoResponse {
    debug!("doing oauth_authorize");
    if let Some(_client) = state
        .validate_client(&params.client_id, &params.redirect_uri)
        .await
    {
        let request_state = params.state.clone().unwrap_or_default();

        // PKCE is required, and only S256 is supported (see the server
        // metadata). The client and redirect URI are valid here, so the error
        // goes back to the client (RFC 7636 section 4.4.1).
        let code_challenge = params.code_challenge.clone().unwrap_or_default();
        if code_challenge.is_empty() || params.code_challenge_method.as_deref() != Some("S256") {
            return redirect_to_client(
                &params.redirect_uri,
                &[
                    ("error", "invalid_request"),
                    (
                        "error_description",
                        "code_challenge with code_challenge_method=S256 is required",
                    ),
                ],
                &request_state,
            );
        }

        let scopes = params
            .scope
            .clone()
            .unwrap_or_else(|| "Basic scope".to_string());
        let request_id = state
            .create_pending_approval(PendingApproval {
                created_at: chrono::Utc::now(),
                client_id: params.client_id.clone(),
                redirect_uri: params.redirect_uri,
                scope: params.scope.unwrap_or_default(),
                state: request_state,
                code_challenge,
            })
            .await;
        let template = OAuthAuthorizeTemplate {
            client_id: params.client_id,
            request_id,
            scopes,
        };

        Html(template.render().unwrap()).into_response()
    } else {
        (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "error": "invalid_request",
                "error_description": "invalid client id or redirect uri"
            })),
        )
            .into_response()
    }
}

// handle approval of authorization
#[derive(Debug, Deserialize)]
struct ApprovalForm {
    request_id: String,
    approved: String,
}

async fn oauth_approve(
    State(state): State<Arc<McpOAuthStore>>,
    Form(form): Form<ApprovalForm>,
) -> impl IntoResponse {
    // The request id comes from our own consent form and works once. The
    // client, redirect URI and challenge come from the stored request, never
    // from the form. This does not tie the form to a browser session: the demo
    // has no login.
    let Some(pending) = state.take_pending_approval(&form.request_id).await else {
        return oauth_error(
            "invalid_request",
            "unknown or expired authorization request",
        );
    };

    if form.approved != "true" {
        // user rejected the authorization request
        return redirect_to_client(
            &pending.redirect_uri,
            &[
                ("error", "access_denied"),
                (
                    "error_description",
                    "user rejected the authorization request",
                ),
            ],
            &pending.state,
        );
    }

    // user approved the authorization request, generate authorization code
    let session_id = Uuid::new_v4().to_string();
    let auth_code = format!("mcp-code-{}", session_id);

    // create new session record authorization information
    let session_id = state
        .create_auth_session(
            pending.client_id.clone(),
            pending.redirect_uri.clone(),
            pending.code_challenge.clone(),
            Some(pending.scope.clone()),
            Some(pending.state.clone()),
            session_id.clone(),
        )
        .await;

    // create token
    let created_token = AuthToken {
        access_token: format!("tp-token-{}", Uuid::new_v4()),
        token_type: "Bearer".to_string(),
        expires_in: 3600,
        refresh_token: format!("tp-refresh-{}", Uuid::new_v4()),
        scope: Some(pending.scope.clone()),
    };

    // update session token
    if let Err(e) = state
        .update_auth_session_token(&session_id, created_token)
        .await
    {
        error!("Failed to update session token: {}", e);
    }

    // redirect back to client, with authorization code
    info!("authorization approved for client {}", pending.client_id);
    redirect_to_client(
        &pending.redirect_uri,
        &[("code", &auth_code)],
        &pending.state,
    )
}

// Handle token request from the MCP client
async fn oauth_token(
    State(state): State<Arc<McpOAuthStore>>,
    request: axum::http::Request<Body>,
) -> impl IntoResponse {
    info!("Received token request");

    let basic_client_id = basic_auth_client_id(request.headers());
    let bytes = match axum::body::to_bytes(request.into_body(), usize::MAX).await {
        Ok(bytes) => bytes,
        Err(e) => {
            error!("can't read request body: {}", e);
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({
                    "error": "invalid_request",
                    "error_description": "can't read request body"
                })),
            )
                .into_response();
        }
    };

    let token_req = match serde_urlencoded::from_bytes::<TokenRequest>(&bytes) {
        Ok(form) => {
            info!(
                "parsed token request: grant_type={} client_id={}",
                form.grant_type, form.client_id
            );
            form
        }
        Err(e) => {
            error!("can't parse form data: {}", e);
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(serde_json::json!({
                    "error": "invalid_request",
                    "error_description": format!("can't parse form data: {}", e)
                })),
            )
                .into_response();
        }
    };
    if token_req.grant_type == "refresh_token" {
        warn!("this easy server only support authorization_code now");
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "error": "unsupported_grant_type",
                "error_description": "only authorization_code is supported"
            })),
        )
            .into_response();
    }
    if token_req.grant_type != "authorization_code" {
        info!("unsupported grant type: {}", token_req.grant_type);
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "error": "unsupported_grant_type",
                "error_description": "only authorization_code is supported"
            })),
        )
            .into_response();
    }

    // get session_id from code
    if !token_req.code.starts_with("mcp-code-") {
        info!("invalid authorization code");
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "error": "invalid_grant",
                "error_description": "invalid authorization code"
            })),
        )
            .into_response();
    }

    // Confidential clients may authenticate with HTTP Basic instead of sending
    // `client_id` in the body (RFC 6749 §2.3.1).
    // A public client has to send `client_id` (RFC 6749 section 4.1.3).
    let client_id = match (token_req.client_id.is_empty(), basic_client_id) {
        (false, _) => token_req.client_id.clone(),
        (true, Some(basic_client_id)) => basic_client_id,
        (true, None) => return oauth_error("invalid_request", "client_id is required"),
    };

    // Only look up the client here. A wrong redirect URI is checked below
    // against the stored request, so it spends the code and returns
    // `invalid_grant` (RFC 6749 section 5.2).
    let client = state.clients.read().await.get(&client_id).cloned();
    match client {
        Some(_) => {
            let session_id = token_req.code.replacen("mcp-code-", "", 1);

            // A code works once. Take it out of the store before checking
            // anything else, so a failed attempt cannot be retried.
            let Some(session) = state.take_auth_session(&session_id).await else {
                info!("unknown or already used authorization code");
                return oauth_error("invalid_grant", "invalid authorization code");
            };

            if chrono::Utc::now() - session.created_at
                > chrono::Duration::minutes(REQUEST_LIFETIME_MINUTES)
            {
                info!("authorization code expired");
                return oauth_error("invalid_grant", "authorization code expired");
            }

            // The code must be redeemed by the client it was issued to. OAuth
            // 2.1 clients do not send a redirect URI here, but one that is
            // sent must match the authorization request. An empty value counts
            // as not sent (RFC 6749 section 3.2).
            if session.client_id != client_id
                || (!token_req.redirect_uri.is_empty()
                    && session.redirect_uri != token_req.redirect_uri)
            {
                info!("authorization code used by another client or redirect uri");
                return oauth_error(
                    "invalid_grant",
                    "authorization code was not issued to this client and redirect uri",
                );
            }

            // PKCE (RFC 7636 section 4.6): the verifier must match the
            // challenge from the authorization request.
            let verifier = token_req.code_verifier.as_deref().unwrap_or_default();
            if !is_valid_code_verifier(verifier)
                || pkce_s256_challenge(verifier) != session.code_challenge
            {
                info!("code_verifier missing or does not match");
                return oauth_error("invalid_grant", "code_verifier does not match");
            }

            // create mcp access token
            match state.create_mcp_token(&session).await {
                Ok(token) => {
                    info!("successfully created access token");
                    (
                        StatusCode::OK,
                        Json(serde_json::json!({
                            "access_token": token.access_token,
                            "token_type": token.token_type,
                            "expires_in": token.expires_in,
                            "refresh_token": token.refresh_token,
                            "scope": token.scope,
                        })),
                    )
                        .into_response()
                }
                Err(e) => {
                    error!("failed to create access token: {}", e);
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(serde_json::json!({
                            "error": "server_error",
                            "error_description": format!("failed to create access token: {}", e)
                        })),
                    )
                        .into_response()
                }
            }
        }
        None => {
            info!("unknown client id: {}", client_id);
            (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({
                    "error": "invalid_client",
                    "error_description": "unknown client id"
                })),
            )
                .into_response()
        }
    }
}

/// The client id from an HTTP Basic `Authorization` header, if present. The
/// scheme name is case-insensitive (RFC 9110 section 11.1).
fn basic_auth_client_id(headers: &HeaderMap) -> Option<String> {
    let authorization = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, encoded) = authorization.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("basic") {
        return None;
    }
    let encoded = encoded.trim_start();
    let credentials = String::from_utf8(BASE64_STANDARD.decode(encoded).ok()?).ok()?;
    let (client_id, _client_secret) = credentials.split_once(':')?;
    Some(client_id.to_string())
}

/// The token of an `Authorization: Bearer <token>` header. The scheme name is
/// case-insensitive (RFC 9110 section 11.1). The token itself is not.
fn bearer_token(authorization: &str) -> Option<&str> {
    let (scheme, token) = authorization.split_once(' ')?;
    let token = token.trim_start();
    (scheme.eq_ignore_ascii_case("bearer") && !token.is_empty()).then_some(token)
}

// Auth middleware for MCP connections
async fn validate_token_middleware(
    State(token_store): State<Arc<McpOAuthStore>>,
    request: Request<axum::body::Body>,
    next: Next,
) -> Response {
    debug!("validate_token_middleware");
    // Extract the access token from the Authorization header
    let auth_header = request.headers().get("Authorization");
    let token = match auth_header {
        Some(header) => {
            let header_str = header.to_str().unwrap_or("");
            if let Some(stripped) = bearer_token(header_str) {
                stripped.to_string()
            } else {
                return unauthorized();
            }
        }
        None => {
            return unauthorized();
        }
    };

    // Validate the token
    match token_store.validate_token(&token).await {
        Some(_) => next.run(request).await,
        None => unauthorized(),
    }
}

/// A 401 whose `WWW-Authenticate` challenge points clients at the protected
/// resource metadata, so they can discover the authorization server (RFC 9728).
fn unauthorized() -> Response {
    let challenge = format!(
        r#"Bearer resource_metadata="http://{}{}""#,
        BIND_ADDRESS, RESOURCE_METADATA_PATH
    );
    (
        StatusCode::UNAUTHORIZED,
        [(header::WWW_AUTHENTICATE, challenge)],
    )
        .into_response()
}

// handle protected resource metadata request (RFC 9728)
async fn oauth_protected_resource() -> impl IntoResponse {
    Json(serde_json::json!({
        "resource": format!("http://{}/mcp", BIND_ADDRESS),
        "authorization_servers": [format!("http://{}", BIND_ADDRESS)],
        "scopes_supported": ["profile", "email"],
        "bearer_methods_supported": ["header"],
    }))
}

// handle oauth server metadata request
async fn oauth_authorization_server() -> impl IntoResponse {
    let mut metadata = AuthorizationMetadata::default();
    metadata.authorization_endpoint = format!("http://{}/oauth/authorize", BIND_ADDRESS);
    metadata.token_endpoint = format!("http://{}/oauth/token", BIND_ADDRESS);
    metadata.scopes_supported = Some(vec!["profile".to_string(), "email".to_string()]);
    metadata.registration_endpoint = Some(format!("http://{}/oauth/register", BIND_ADDRESS));
    metadata.response_types_supported = Some(vec!["code".to_string()]);
    metadata.code_challenge_methods_supported = Some(vec!["S256".to_string()]);
    metadata.issuer = Some(format!("http://{}", BIND_ADDRESS));
    metadata.jwks_uri = Some(format!("http://{}/oauth/jwks", BIND_ADDRESS));
    debug!("metadata: {:?}", metadata);
    (StatusCode::OK, Json(metadata))
}

// handle client registration request
async fn oauth_register(
    State(state): State<Arc<McpOAuthStore>>,
    Json(req): Json<LocalClientRegistrationRequest>,
) -> impl IntoResponse {
    debug!("register request: {:?}", req);
    if req.redirect_uris.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "error": "invalid_request",
                "error_description": "at least one redirect uri is required"
            })),
        )
            .into_response();
    }

    // generate client id and secret
    let client_id = format!("client-{}", Uuid::new_v4());
    let client_secret = generate_random_string(32);

    let client = OAuthClientConfig::new(client_id.clone(), req.redirect_uris[0].clone())
        .with_client_secret(client_secret.clone());

    state
        .clients
        .write()
        .await
        .insert(client_id.clone(), client);

    // return client information
    let mut response = ClientRegistrationResponse::new(client_id, req.redirect_uris);
    response.client_secret = Some(client_secret);
    response.client_name = Some(req.client_name);

    (StatusCode::CREATED, Json(response)).into_response()
}

// Log all HTTP requests
async fn log_request(request: Request<Body>, next: Next) -> Response {
    let method = request.method().clone();
    let uri = request.uri().clone();
    let version = request.version();

    // Log headers
    let headers = request.headers().clone();
    let mut header_log = String::new();
    for (key, value) in headers.iter() {
        // Never log credentials.
        let sensitive = key == header::AUTHORIZATION
            || key == header::PROXY_AUTHORIZATION
            || key == header::COOKIE;
        let value_str = if sensitive {
            "<redacted>"
        } else {
            value.to_str().unwrap_or("<binary>")
        };
        header_log.push_str(&format!("\n  {}: {}", key, value_str));
    }

    // Try to get request body for form submissions
    let content_type = headers
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");

    let request_info = if content_type.contains("application/x-www-form-urlencoded")
        || content_type.contains("application/json")
    {
        format!(
            "{} {} {:?}{}\nContent-Type: {}",
            method, uri, version, header_log, content_type
        )
    } else {
        format!("{} {} {:?}{}", method, uri, version, header_log)
    };

    info!("REQUEST: {}", request_info);

    // Call the actual handler
    let response = next.run(request).await;

    // Log response status
    let status = response.status();
    info!("RESPONSE: {} for {} {}", status, method, uri);

    response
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

    // Create the OAuth store
    let oauth_store = Arc::new(McpOAuthStore::new());

    // Set up port
    let addr = BIND_ADDRESS.parse::<SocketAddr>()?;

    // Create streamable HTTP service for MCP
    let mcp_service: StreamableHttpService<Counter, LocalSessionManager> =
        StreamableHttpService::new(
            || Ok(Counter::new()),
            LocalSessionManager::default().into(),
            StreamableHttpServerConfig::default(),
        );

    // Create protected MCP routes (require authorization). `route_layer` keeps
    // the check off unmatched paths, which should 404 instead of 401.
    let protected_mcp_router = Router::new()
        .route_service("/mcp", mcp_service)
        .route_layer(middleware::from_fn_with_state(
            oauth_store.clone(),
            validate_token_middleware,
        ));

    // Create CORS layer for the oauth authorization server endpoint
    let cors_layer = CorsLayer::new()
        .allow_origin(Any)
        .allow_methods(Any)
        .allow_headers(Any);

    // Create a sub-router for the oauth authorization server endpoint with CORS
    let oauth_server_router = Router::new()
        .route(
            RESOURCE_METADATA_PATH,
            get(oauth_protected_resource).options(oauth_protected_resource),
        )
        .route(
            "/.well-known/oauth-authorization-server",
            get(oauth_authorization_server).options(oauth_authorization_server),
        )
        .route("/oauth/token", post(oauth_token).options(oauth_token))
        .route(
            "/oauth/register",
            post(oauth_register).options(oauth_register),
        )
        .layer(cors_layer)
        .with_state(oauth_store.clone());

    // Create HTTP router with request logging middleware
    let app = Router::new()
        .route("/", get(index))
        .route("/oauth/authorize", get(oauth_authorize))
        .route("/oauth/approve", post(oauth_approve))
        .merge(oauth_server_router) // Merge the CORS-enabled oauth server router
        .merge(protected_mcp_router)
        .with_state(oauth_store.clone())
        .layer(middleware::from_fn(log_request));

    // Start HTTP server
    info!("MCP OAuth Server started on {}", addr);
    let listener = tokio::net::TcpListener::bind(addr).await?;

    axum::serve(listener, app)
        .with_graceful_shutdown(async {
            tokio::signal::ctrl_c().await.ok();
            info!("Shutting down...");
        })
        .await?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use axum::body::to_bytes;

    use super::*;

    const REDIRECT: &str = "http://localhost:8080/callback";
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

    fn authorize_query(challenge: Option<&str>, method: Option<&str>) -> AuthorizeQuery {
        AuthorizeQuery {
            response_type: "code".into(),
            client_id: "mcp-client".into(),
            redirect_uri: REDIRECT.into(),
            scope: None,
            state: Some("xyz".into()),
            code_challenge: challenge.map(Into::into),
            code_challenge_method: method.map(Into::into),
        }
    }

    // Run the authorize step and return the request id from the consent page.
    async fn start_request(store: &Arc<McpOAuthStore>) -> String {
        let response = oauth_authorize(
            Query(authorize_query(Some(CHALLENGE), Some("S256"))),
            State(store.clone()),
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::OK);
        let page = String::from_utf8(
            to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        let marker = r#"name="request_id" value=""#;
        let start = page.find(marker).unwrap() + marker.len();
        page[start..start + page[start..].find('"').unwrap()].to_string()
    }

    // Run the authorize and approve steps and return the authorization code.
    async fn issue_code(store: &Arc<McpOAuthStore>) -> String {
        let request_id = start_request(store).await;

        let response = oauth_approve(
            State(store.clone()),
            Form(ApprovalForm {
                request_id,
                approved: "true".into(),
            }),
        )
        .await
        .into_response();
        let location = response
            .headers()
            .get(header::LOCATION)
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        let url = Url::parse(&location).unwrap();
        assert!(location.starts_with(REDIRECT));
        assert_eq!(
            url.query_pairs().find(|(k, _)| k == "state").unwrap().1,
            "xyz"
        );
        url.query_pairs()
            .find(|(k, _)| k == "code")
            .unwrap()
            .1
            .to_string()
    }

    async fn redeem(
        store: &Arc<McpOAuthStore>,
        code: &str,
        client_id: &str,
        verifier: Option<&str>,
    ) -> StatusCode {
        redeem_with(store, code, Some(client_id), Some(REDIRECT), verifier)
            .await
            .0
    }

    // Returns the status and the `error` field of the response body.
    async fn redeem_with(
        store: &Arc<McpOAuthStore>,
        code: &str,
        client_id: Option<&str>,
        redirect_uri: Option<&str>,
        verifier: Option<&str>,
    ) -> (StatusCode, String) {
        let mut fields = vec![("grant_type", "authorization_code"), ("code", code)];
        if let Some(client_id) = client_id {
            fields.push(("client_id", client_id));
        }
        if let Some(redirect_uri) = redirect_uri {
            fields.push(("redirect_uri", redirect_uri));
        }
        let mut body = serde_urlencoded::to_string(fields).unwrap();
        if let Some(verifier) = verifier {
            body.push_str(&format!("&code_verifier={verifier}"));
        }
        let request = Request::builder()
            .method("POST")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(body))
            .unwrap();
        let response = oauth_token(State(store.clone()), request)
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
    async fn code_is_redeemed_with_the_right_verifier_once() {
        let store = Arc::new(McpOAuthStore::new());
        let code = issue_code(&store).await;
        assert_eq!(
            redeem(&store, &code, "mcp-client", Some(VERIFIER)).await,
            StatusCode::OK
        );
        assert_eq!(
            redeem(&store, &code, "mcp-client", Some(VERIFIER)).await,
            StatusCode::BAD_REQUEST
        );
    }

    #[tokio::test]
    async fn wrong_or_missing_verifier_is_refused_and_spends_the_code() {
        let store = Arc::new(McpOAuthStore::new());
        for verifier in [None, Some("too-short"), Some(&"a".repeat(60)[..])] {
            let code = issue_code(&store).await;
            assert_eq!(
                redeem(&store, &code, "mcp-client", verifier).await,
                StatusCode::BAD_REQUEST
            );
            assert_eq!(
                redeem(&store, &code, "mcp-client", Some(VERIFIER)).await,
                StatusCode::BAD_REQUEST
            );
        }
    }

    #[tokio::test]
    async fn expired_code_is_refused() {
        let store = Arc::new(McpOAuthStore::new());
        let code = issue_code(&store).await;
        let session_id = code.replacen("mcp-code-", "", 1);
        store
            .auth_sessions
            .write()
            .await
            .get_mut(&session_id)
            .unwrap()
            .created_at = chrono::Utc::now() - chrono::Duration::minutes(11);
        assert_eq!(
            redeem(&store, &code, "mcp-client", Some(VERIFIER)).await,
            StatusCode::BAD_REQUEST
        );
    }

    #[tokio::test]
    async fn expired_consent_request_is_refused() {
        let store = Arc::new(McpOAuthStore::new());
        let request_id = start_request(&store).await;
        store
            .pending_approvals
            .write()
            .await
            .get_mut(&request_id)
            .unwrap()
            .created_at = chrono::Utc::now() - chrono::Duration::minutes(11);
        let response = oauth_approve(
            State(store),
            Form(ApprovalForm {
                request_id,
                approved: "true".into(),
            }),
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(response.headers().get(header::LOCATION).is_none());
    }

    #[tokio::test]
    async fn wrong_redirect_is_invalid_grant_and_spends_the_code() {
        let store = Arc::new(McpOAuthStore::new());
        let code = issue_code(&store).await;
        let attempt = redeem_with(
            &store,
            &code,
            Some("mcp-client"),
            Some("http://localhost:8080/other"),
            Some(VERIFIER),
        )
        .await;
        assert_eq!(attempt, (StatusCode::BAD_REQUEST, "invalid_grant".into()));
        // the failed attempt used the code up
        assert_eq!(
            redeem(&store, &code, "mcp-client", Some(VERIFIER)).await,
            StatusCode::BAD_REQUEST
        );
    }

    #[tokio::test]
    async fn redirect_uri_may_be_left_out() {
        let store = Arc::new(McpOAuthStore::new());
        let code = issue_code(&store).await;
        let attempt = redeem_with(&store, &code, Some("mcp-client"), None, Some(VERIFIER)).await;
        assert_eq!(attempt.0, StatusCode::OK);
        // an empty value counts as left out
        let code = issue_code(&store).await;
        let attempt =
            redeem_with(&store, &code, Some("mcp-client"), Some(""), Some(VERIFIER)).await;
        assert_eq!(attempt.0, StatusCode::OK);
    }

    #[tokio::test]
    async fn code_is_refused_for_another_client() {
        let store = Arc::new(McpOAuthStore::new());
        store.clients.write().await.insert(
            "other".to_string(),
            OAuthClientConfig::new("other", REDIRECT),
        );
        let code = issue_code(&store).await;
        assert_eq!(
            redeem(&store, &code, "other", Some(VERIFIER)).await,
            StatusCode::BAD_REQUEST
        );
    }

    #[tokio::test]
    async fn authorize_without_s256_challenge_is_an_error_redirect() {
        let store = Arc::new(McpOAuthStore::new());
        for query in [
            authorize_query(None, None),
            authorize_query(Some(CHALLENGE), None),
            authorize_query(Some(CHALLENGE), Some("plain")),
            authorize_query(Some(""), Some("S256")),
        ] {
            let response = oauth_authorize(Query(query), State(store.clone()))
                .await
                .into_response();
            let location = response
                .headers()
                .get(header::LOCATION)
                .unwrap()
                .to_str()
                .unwrap();
            assert!(location.starts_with(REDIRECT));
            assert!(location.contains("error=invalid_request"));
            assert!(location.contains("state=xyz"));
            assert!(!location.contains("code="));
        }
    }

    #[tokio::test]
    async fn authorize_with_unregistered_redirect_does_not_redirect() {
        let store = Arc::new(McpOAuthStore::new());
        let mut query = authorize_query(Some(CHALLENGE), Some("S256"));
        query.redirect_uri = "http://attacker.invalid/cb".into();
        let response = oauth_authorize(Query(query), State(store))
            .await
            .into_response();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(response.headers().get(header::LOCATION).is_none());
    }

    #[tokio::test]
    async fn approval_needs_a_request_id_from_the_consent_form() {
        let store = Arc::new(McpOAuthStore::new());
        let response = oauth_approve(
            State(store),
            Form(ApprovalForm {
                request_id: "guessed".into(),
                approved: "true".into(),
            }),
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(response.headers().get(header::LOCATION).is_none());
    }

    #[tokio::test]
    async fn consent_request_id_works_only_once() {
        let store = Arc::new(McpOAuthStore::new());
        let request_id = start_request(&store).await;
        let approve = |request_id: String| {
            oauth_approve(
                State(store.clone()),
                Form(ApprovalForm {
                    request_id,
                    approved: "true".into(),
                }),
            )
        };
        let first = approve(request_id.clone()).await.into_response();
        assert!(first.headers().get(header::LOCATION).is_some());
        let second = approve(request_id).await.into_response();
        assert_eq!(second.status(), StatusCode::BAD_REQUEST);
        assert!(second.headers().get(header::LOCATION).is_none());
    }

    #[tokio::test]
    async fn token_request_needs_a_client_id() {
        let store = Arc::new(McpOAuthStore::new());
        let code = issue_code(&store).await;
        // neither a client_id field nor an Authorization header, or an empty one
        for client_id in [None, Some("")] {
            let attempt =
                redeem_with(&store, &code, client_id, Some(REDIRECT), Some(VERIFIER)).await;
            assert_eq!(attempt, (StatusCode::BAD_REQUEST, "invalid_request".into()));
        }
        // a client that authenticates with HTTP Basic does not repeat the id, and the
        // scheme name is case-insensitive (RFC 9110 section 11.1)
        for authorization in [
            "Basic bWNwLWNsaWVudDpzZWNyZXQ=",
            "basic bWNwLWNsaWVudDpzZWNyZXQ=",
            "bAsIc bWNwLWNsaWVudDpzZWNyZXQ=",
            "Basic  bWNwLWNsaWVudDpzZWNyZXQ=",
        ] {
            let code = issue_code(&store).await;
            let body = serde_urlencoded::to_string([
                ("grant_type", "authorization_code"),
                ("code", code.as_str()),
                ("redirect_uri", REDIRECT),
                ("code_verifier", VERIFIER),
            ])
            .unwrap();
            let request = Request::builder()
                .method("POST")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .header(header::AUTHORIZATION, authorization)
                .body(Body::from(body))
                .unwrap();
            let response = oauth_token(State(store.clone()), request)
                .await
                .into_response();
            assert_eq!(response.status(), StatusCode::OK, "{authorization}");
        }
        // another scheme does not name a client
        let code = issue_code(&store).await;
        let body = serde_urlencoded::to_string([
            ("grant_type", "authorization_code"),
            ("code", code.as_str()),
            ("redirect_uri", REDIRECT),
            ("code_verifier", VERIFIER),
        ])
        .unwrap();
        let request = Request::builder()
            .method("POST")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .header(header::AUTHORIZATION, "Bearer bWNwLWNsaWVudDpzZWNyZXQ=")
            .body(Body::from(body))
            .unwrap();
        let response = oauth_token(State(store.clone()), request)
            .await
            .into_response();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn verifier_must_have_the_rfc_7636_form_even_if_it_matches_the_challenge() {
        // a 10 character verifier that does match its own challenge
        let short = "short-code";
        let store = Arc::new(McpOAuthStore::new());
        let code = issue_code(&store).await;
        let session_id = code.replacen("mcp-code-", "", 1);
        store
            .auth_sessions
            .write()
            .await
            .get_mut(&session_id)
            .unwrap()
            .code_challenge = pkce_s256_challenge(short);
        let attempt = redeem_with(
            &store,
            &code,
            Some("mcp-client"),
            Some(REDIRECT),
            Some(short),
        )
        .await;
        assert_eq!(attempt, (StatusCode::BAD_REQUEST, "invalid_grant".into()));
    }
}
