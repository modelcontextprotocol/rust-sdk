use std::{
    collections::{HashMap, HashSet},
    future::Future,
    net::{Ipv4Addr, Ipv6Addr},
    pin::Pin,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use async_trait::async_trait;
use futures::StreamExt;
use oauth2::{
    AsyncHttpClient, AuthType, AuthUrl, AuthorizationCode, ClientId, ClientSecret, CsrfToken,
    EmptyExtraTokenFields, ExtraTokenFields, HttpRequest, HttpResponse, PkceCodeChallenge,
    PkceCodeVerifier, RedirectUrl, RefreshToken, RequestTokenError, Scope, StandardTokenResponse,
    TokenResponse, TokenUrl,
    basic::{BasicErrorResponseType, BasicTokenType},
};
use reqwest::{
    Client as ReqwestClient, IntoUrl, StatusCode, Url,
    header::{AUTHORIZATION, CONTENT_TYPE, LOCATION, WWW_AUTHENTICATE},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;
use tokio::sync::{Mutex, RwLock};
use tracing::{debug, warn};
use url::Host;

use crate::transport::common::http_header::HEADER_MCP_PROTOCOL_VERSION;

#[cfg(feature = "auth-enterprise-managed")]
pub mod enterprise;
mod metadata_resolver;
pub use metadata_resolver::OAuthAddressPolicy;

const DEFAULT_HTTP_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_OAUTH_HTTP_RESPONSE_BODY_BYTES: usize = 1024 * 1024;
const MAX_OAUTH_REDIRECTS: usize = 10;
const CLOUD_METADATA_HOSTS: &[&str] = &[
    "metadata",
    "metadata.google.internal",
    "metadata.azure.internal",
];

/// Redirect handling requested for an outbound OAuth HTTP operation.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum OAuthHttpRedirectPolicy {
    /// Follow redirects using the client's normal limits.
    #[default]
    Follow,
    /// Return the redirect response without following its location.
    Stop,
}

/// A complete outbound HTTP operation requested by the OAuth implementation.
#[non_exhaustive]
pub struct OAuthHttpRequest {
    /// HTTP request with an absolute URI and buffered body.
    pub request: HttpRequest,
    /// Redirect behavior required by the OAuth operation.
    pub redirect_policy: OAuthHttpRedirectPolicy,
    /// Suggested maximum duration for the operation, or no SDK-specified timeout.
    /// Implementations with their own timeout policy may retain it instead.
    pub timeout: Option<Duration>,
}

impl OAuthHttpRequest {
    fn new(request: HttpRequest, redirect_policy: OAuthHttpRedirectPolicy) -> Self {
        Self {
            request,
            redirect_policy,
            timeout: Some(DEFAULT_HTTP_TIMEOUT),
        }
    }
}

/// Type-erased error returned by an [`OAuthHttpClient`].
pub type OAuthHttpClientError = Box<dyn std::error::Error + Send + Sync>;

#[derive(Debug, Error)]
enum OAuthHttpError {
    #[error("OAuth HTTP response body exceeds {0} bytes")]
    ResponseBodyTooLarge(usize),
    #[error("unexpected HTTP status {0}")]
    UnexpectedStatus(StatusCode),
    #[error("OAuth discovery redirect to non-same-origin URL rejected: {0}")]
    CrossOriginRedirect(Url),
    #[error("OAuth request exceeded {0} redirects")]
    TooManyRedirects(usize),
    #[error("OAuth request to `{0}` rejected: address not allowed for this resource")]
    DisallowedAddress(Url),
}

/// Future returned by [`OAuthHttpClient::execute`].
pub type OAuthHttpClientFuture<'a> =
    Pin<Box<dyn Future<Output = Result<HttpResponse, OAuthHttpClientError>> + Send + 'a>>;

/// Executes every outbound HTTP request made by the OAuth state machine.
///
/// Implementations may route requests through a remote execution environment.
/// They must honor the request's redirect policy and return the raw response
/// status, headers, and body.
pub trait OAuthHttpClient: Send + Sync {
    /// Execute one OAuth HTTP operation.
    fn execute(&self, request: OAuthHttpRequest) -> OAuthHttpClientFuture<'_>;
}

/// Create an OAuth HTTP client with the SDK's default reqwest configuration.
///
/// Honors each request's redirect policy, with a 30-second timeout and bounded
/// response bodies. Enable a TLS feature such as `reqwest` for HTTPS requests.
/// Implement [`OAuthHttpClient`] instead when custom network policy is required.
///
/// This client does not filter resolved addresses. [`AuthorizationManager::new`]
/// builds a client that does.
pub fn default_oauth_http_client() -> Result<impl OAuthHttpClient, AuthError> {
    let client = ReqwestClient::builder()
        .timeout(DEFAULT_HTTP_TIMEOUT)
        .build()
        .map_err(|error| AuthError::InternalError(error.to_string()))?;
    ReqwestOAuthHttpClient::new(client)
}

struct ReqwestOAuthHttpClient {
    follow_redirects: ReqwestClient,
    stop_redirects: ReqwestClient,
    address_policy: Option<OAuthAddressPolicy>,
}

impl ReqwestOAuthHttpClient {
    fn new(follow_redirects: ReqwestClient) -> Result<Self, AuthError> {
        let stop_redirects = ReqwestClient::builder()
            .timeout(DEFAULT_HTTP_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|error| AuthError::InternalError(error.to_string()))?;
        Ok(Self {
            follow_redirects,
            stop_redirects,
            address_policy: None,
        })
    }

    /// Both clients resolve names through `resolver`, and requests and
    /// redirects to IP-literal hosts are checked against its policy.
    fn with_resolver(
        resolver: Arc<metadata_resolver::MetadataAddressResolver>,
    ) -> Result<Self, AuthError> {
        let build = |redirect: reqwest::redirect::Policy| {
            ReqwestClient::builder()
                .timeout(DEFAULT_HTTP_TIMEOUT)
                .redirect(redirect)
                .dns_resolver(resolver.clone())
                .build()
                .map_err(|error| AuthError::InternalError(error.to_string()))
        };
        let policy = resolver.policy;
        let follow = reqwest::redirect::Policy::custom(move |attempt| {
            if !policy.allows_url(attempt.url()) {
                let error = OAuthHttpError::DisallowedAddress(attempt.url().clone());
                warn!("{error}");
                attempt.error(error)
            } else if attempt.previous().len() > MAX_OAUTH_REDIRECTS {
                attempt.error(OAuthHttpError::TooManyRedirects(MAX_OAUTH_REDIRECTS))
            } else {
                attempt.follow()
            }
        });
        Ok(Self {
            follow_redirects: build(follow)?,
            stop_redirects: build(reqwest::redirect::Policy::none())?,
            address_policy: Some(policy),
        })
    }
}

impl OAuthHttpClient for ReqwestOAuthHttpClient {
    fn execute(&self, request: OAuthHttpRequest) -> OAuthHttpClientFuture<'_> {
        Box::pin(async move {
            let OAuthHttpRequest {
                request,
                redirect_policy,
                ..
            } = request;
            let client = match redirect_policy {
                OAuthHttpRedirectPolicy::Follow => &self.follow_redirects,
                OAuthHttpRedirectPolicy::Stop => &self.stop_redirects,
            };
            let request = reqwest::Request::try_from(request)
                .map_err(|error| Box::new(error) as OAuthHttpClientError)?;
            if let Some(policy) = &self.address_policy
                && !policy.allows_url(request.url())
            {
                let error = OAuthHttpError::DisallowedAddress(request.url().clone());
                warn!("{error}");
                return Err(Box::new(error) as OAuthHttpClientError);
            }
            let response = client
                .execute(request)
                .await
                .map_err(|error| Box::new(error) as OAuthHttpClientError)?;

            let mut builder = oauth2::http::Response::builder()
                .status(response.status())
                .version(response.version());
            for (name, value) in response.headers() {
                builder = builder.header(name, value);
            }
            let mut body = Vec::new();
            let mut body_stream = response.bytes_stream();
            while let Some(chunk) = body_stream.next().await {
                let chunk = chunk.map_err(|error| Box::new(error) as OAuthHttpClientError)?;
                if chunk.len() > MAX_OAUTH_HTTP_RESPONSE_BODY_BYTES - body.len() {
                    return Err(Box::new(OAuthHttpError::ResponseBodyTooLarge(
                        MAX_OAUTH_HTTP_RESPONSE_BODY_BYTES,
                    )) as OAuthHttpClientError);
                }
                body.extend_from_slice(&chunk);
            }
            builder
                .body(body)
                .map_err(|error| Box::new(error) as OAuthHttpClientError)
        })
    }
}

struct OAuth2HttpClient<'a> {
    client: &'a dyn OAuthHttpClient,
    redirect_policy: OAuthHttpRedirectPolicy,
}

#[derive(Debug)]
struct OAuth2HttpClientError(OAuthHttpClientError);

impl std::fmt::Display for OAuth2HttpClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("OAuth HTTP request failed")
    }
}

impl std::error::Error for OAuth2HttpClientError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.0.as_ref())
    }
}

impl<'c> AsyncHttpClient<'c> for OAuth2HttpClient<'_> {
    type Error = OAuth2HttpClientError;

    type Future = std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<HttpResponse, Self::Error>> + Send + 'c>,
    >;

    fn call(&'c self, request: HttpRequest) -> Self::Future {
        Box::pin(async move {
            self.client
                .execute(OAuthHttpRequest::new(request, self.redirect_policy))
                .await
                .map_err(OAuth2HttpClientError)
        })
    }
}

const DEFAULT_EXCHANGE_URL: &str = "http://localhost";

/// Default OIDC Dynamic Client Registration `application_type` (SEP-837)
const DEFAULT_APPLICATION_TYPE: &str = "native";

/// Stored credentials for OAuth2 authorization
#[derive(Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct StoredCredentials {
    pub client_id: String,
    pub token_response: Option<OAuthTokenResponse>,
    #[serde(default)]
    pub granted_scopes: Vec<String>,
    #[serde(default)]
    pub token_received_at: Option<u64>,
    /// The authorization server these credentials came from: its `issuer`, or
    /// its token endpoint when its metadata has no `issuer`.
    ///
    /// The SDK records this on every save.
    /// [`AuthorizationManager::initialize_from_store`] restores tokens, and
    /// [`AuthorizationManager::refresh_token`] refreshes them, only when it
    /// names the expected authorization server, so keep it when persisting
    /// credentials.
    #[serde(default)]
    pub issuer: Option<String>,
}

impl std::fmt::Debug for StoredCredentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StoredCredentials")
            .field("client_id", &self.client_id)
            .field(
                "token_response",
                &self.token_response.as_ref().map(|_| "[REDACTED]"),
            )
            .field("granted_scopes", &self.granted_scopes)
            .field("token_received_at", &self.token_received_at)
            .field("issuer", &self.issuer)
            .finish()
    }
}

impl StoredCredentials {
    /// Create a new `StoredCredentials` instance.
    ///
    /// No authorization server is recorded, so
    /// [`AuthorizationManager::initialize_from_store`] discards these
    /// credentials and [`AuthorizationManager::refresh_token`] refuses them.
    /// Call [`Self::with_issuer`] before saving credentials the SDK will load
    /// or refresh.
    pub fn new(
        client_id: String,
        token_response: Option<OAuthTokenResponse>,
        granted_scopes: Vec<String>,
        token_received_at: Option<u64>,
    ) -> Self {
        Self {
            client_id,
            token_response,
            granted_scopes,
            token_received_at,
            issuer: None,
        }
    }

    /// Record the authorization server the credentials came from: its
    /// `issuer`, or its token endpoint when its metadata has no `issuer`.
    pub fn with_issuer(mut self, issuer: Option<String>) -> Self {
        self.issuer = issuer;
        self
    }

    /// Whether these credentials are recorded for the authorization server
    /// with this `issuer`, or with this `token_endpoint` when it has no
    /// `issuer`. `None` when no server is recorded.
    fn recorded_for(&self, issuer: Option<&str>, token_endpoint: &str) -> Option<bool> {
        self.issuer
            .as_deref()
            .map(|recorded| recorded == issuer.unwrap_or(token_endpoint))
    }
}

/// An owned guard held across a credential refresh and its save.
///
/// Stores can wrap a file lock, an owned mutex guard, or another coordination
/// primitive. Dropping this value releases the guard.
#[must_use = "dropping the guard releases refresh coordination"]
pub struct CredentialRefreshGuard {
    _guard: Box<dyn Send>,
}

impl CredentialRefreshGuard {
    /// Wrap a guard whose lifetime coordinates access to the stored credentials.
    pub fn new(guard: impl Send + 'static) -> Self {
        Self {
            _guard: Box::new(guard),
        }
    }
}

/// Trait for storing and retrieving OAuth2 credentials
///
/// Implementations of this trait can provide custom storage backends
/// for OAuth2 credentials, such as file-based storage, keychain integration,
/// or database storage.
///
/// Return [`AuthError::CredentialStoreError`] for backend or locking failures
/// so they remain distinct from errors requiring reauthorization.
#[async_trait]
pub trait CredentialStore: Send + Sync {
    async fn load(&self) -> Result<Option<StoredCredentials>, AuthError>;

    async fn save(&self, credentials: StoredCredentials) -> Result<(), AuthError>;

    async fn clear(&self) -> Result<(), AuthError>;

    /// Optionally handle the provider's definitive rejection of a refresh token.
    ///
    /// Called only for a definitive `invalid_grant` response, with the credentials used
    /// for that exchange, before its refresh guard (if any) is released. Implementations
    /// must not reacquire that guard or change credentials that have since been replaced.
    /// The default leaves credentials unchanged. Callback errors are logged, and the
    /// manager still returns [`AuthError::TokenRefreshRejected`] so callers can reauthorize.
    async fn on_refresh_token_rejected(
        &self,
        _credentials: &StoredCredentials,
    ) -> Result<(), AuthError> {
        Ok(())
    }

    /// Optionally coordinate refreshes that share these credentials.
    ///
    /// The manager acquires this guard before loading credentials and retains it
    /// through the token request and save. `load` and `save` must not reacquire
    /// the same lock. Writers that bypass the guard are not coordinated with it.
    /// The default does not coordinate refreshes.
    async fn acquire_refresh_guard(&self) -> Result<Option<CredentialRefreshGuard>, AuthError> {
        Ok(None)
    }
}

/// In-memory credential store (default implementation)
///
/// This store keeps credentials in memory only and does not persist them
/// between application restarts. This is the default behavior when no
/// custom credential store is provided.
#[derive(Debug, Default, Clone)]
pub struct InMemoryCredentialStore {
    credentials: Arc<RwLock<Option<StoredCredentials>>>,
}

impl InMemoryCredentialStore {
    pub fn new() -> Self {
        Self {
            credentials: Arc::new(RwLock::new(None)),
        }
    }
}

#[async_trait::async_trait]
impl CredentialStore for InMemoryCredentialStore {
    async fn load(&self) -> Result<Option<StoredCredentials>, AuthError> {
        Ok(self.credentials.read().await.clone())
    }

    async fn save(&self, credentials: StoredCredentials) -> Result<(), AuthError> {
        *self.credentials.write().await = Some(credentials);
        Ok(())
    }

    async fn clear(&self) -> Result<(), AuthError> {
        *self.credentials.write().await = None;
        Ok(())
    }
}

/// Stored authorization state for OAuth2 PKCE flow
#[derive(Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct StoredAuthorizationState {
    pub pkce_verifier: String,
    pub csrf_token: String,
    #[serde(default)]
    pub expected_issuer: Option<String>,
    #[serde(default)]
    pub require_issuer: bool,
    pub created_at: u64,
    /// scopes requested in this round, used to resolve the grant when the token response omits
    /// `scope` (RFC 6749 §5.1)
    #[serde(default)]
    pub requested_scopes: Vec<String>,
    /// The token endpoint of the client that created the authorization URL.
    ///
    /// [`AuthorizationManager::get_authorization_url`] records it, and
    /// [`AuthorizationManager::exchange_code_for_token`] completes the
    /// authorization only when its client is configured for the same token
    /// endpoint and issuer, so keep it when persisting authorization state.
    #[serde(default)]
    pub token_endpoint: Option<String>,
    /// effective redirect URI bound to this authorization round
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub redirect_uri: Option<String>,
}

/// `url` without its userinfo, query and fragment, for errors, logs and
/// `Debug` output.
fn url_for_display(url: &str) -> String {
    match Url::parse(url) {
        Ok(mut parsed) => {
            // these fail only for URLs that cannot hold userinfo
            let _ = parsed.set_username("");
            let _ = parsed.set_password(None);
            parsed.set_query(None);
            parsed.set_fragment(None);
            parsed.into()
        }
        Err(_) => url.split(['?', '#']).next().unwrap_or(url).to_string(),
    }
}

impl std::fmt::Debug for StoredAuthorizationState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StoredAuthorizationState")
            .field("pkce_verifier", &"[REDACTED]")
            .field("csrf_token", &"[REDACTED]")
            .field("expected_issuer", &self.expected_issuer)
            .field("require_issuer", &self.require_issuer)
            .field("created_at", &self.created_at)
            .field("requested_scopes", &self.requested_scopes)
            .field(
                "token_endpoint",
                &self.token_endpoint.as_deref().map(url_for_display),
            )
            .field(
                "redirect_uri",
                &self.redirect_uri.as_deref().map(url_for_display),
            )
            .finish()
    }
}

/// A transparent wrapper around a JSON object that captures any extra fields returned by the
/// authorization server during token exchange that are not part of the standard OAuth 2.0 token
/// response.
///
/// OAuth providers may include non-standard fields alongside the
/// standard OAuth fields. Those fields are collected here so callers
/// can inspect them without losing data.
///
/// The inner [`HashMap<String, Value>`] maps field names to their raw JSON values.
///
/// # Accessing extra fields
///
/// Extra fields are available through [`StandardTokenResponse::extra_fields()`], which returns a
/// reference to this struct. Use the inner map (`.0`) to look up individual fields by name:
///
/// ```rust,ignore
/// // Obtain the token response from the AuthorizationManager, then:
/// if let Some(value) = token_response.extra_fields().0.get("vendorSpecificField") {
///     println!("vendorSpecificField = {value}");
/// }
/// ```
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[non_exhaustive]
pub struct VendorExtraTokenFields(pub HashMap<String, Value>);

impl ExtraTokenFields for VendorExtraTokenFields {}

impl StoredAuthorizationState {
    pub fn new(pkce_verifier: &PkceCodeVerifier, csrf_token: &CsrfToken) -> Self {
        Self::new_with_expected_issuer(pkce_verifier, csrf_token, None, false)
    }

    pub fn new_with_expected_issuer(
        pkce_verifier: &PkceCodeVerifier,
        csrf_token: &CsrfToken,
        expected_issuer: Option<String>,
        require_issuer: bool,
    ) -> Self {
        Self {
            pkce_verifier: pkce_verifier.secret().to_string(),
            csrf_token: csrf_token.secret().to_string(),
            expected_issuer,
            require_issuer,
            created_at: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0),
            requested_scopes: Vec::new(),
            token_endpoint: None,
            redirect_uri: None,
        }
    }

    /// record the scopes requested in this authorization round (SEP-2350)
    pub fn with_requested_scopes(mut self, scopes: Vec<String>) -> Self {
        self.requested_scopes = scopes;
        self
    }

    /// Record the token endpoint of the client that created the authorization
    /// URL.
    pub fn with_token_endpoint(mut self, token_endpoint: Option<String>) -> Self {
        self.token_endpoint = token_endpoint;
        self
    }

    /// record the effective redirect URI bound to this authorization round
    pub fn with_redirect_uri(mut self, redirect_uri: impl Into<String>) -> Self {
        self.redirect_uri = Some(redirect_uri.into());
        self
    }

    pub fn into_pkce_verifier(self) -> PkceCodeVerifier {
        PkceCodeVerifier::new(self.pkce_verifier)
    }
}

/// Trait for storing and retrieving OAuth2 authorization state
///
/// Implementations of this trait can provide custom storage backends
/// for OAuth2 PKCE flow state, such as Redis or database storage.
///
/// Implementors are responsible for expiring stale states (e.g., abandoned
/// authorization flows). Use [`StoredAuthorizationState::created_at`] for
/// TTL-based expiration.
///
/// `load` must return the state as it was saved, including
/// [`StoredAuthorizationState::token_endpoint`] and
/// [`StoredAuthorizationState::expected_issuer`]. A state without a token
/// endpoint is not completed. A state that lost its issuer is not completed
/// by a client whose authorization server has an issuer. The error then says
/// the authorization was started with no issuer, because a lost issuer reads
/// the same as an authorization server that has none.
#[async_trait]
pub trait StateStore: Send + Sync {
    async fn save(
        &self,
        csrf_token: &str,
        state: StoredAuthorizationState,
    ) -> Result<(), AuthError>;

    async fn load(&self, csrf_token: &str) -> Result<Option<StoredAuthorizationState>, AuthError>;

    async fn delete(&self, csrf_token: &str) -> Result<(), AuthError>;
}

/// In-memory state store (default implementation)
///
/// This store keeps authorization state in memory only and does not persist
/// between application restarts or across multiple server instances.
#[derive(Debug, Default, Clone)]
pub struct InMemoryStateStore {
    states: Arc<RwLock<HashMap<String, StoredAuthorizationState>>>,
}

impl InMemoryStateStore {
    pub fn new() -> Self {
        Self {
            states: Arc::new(RwLock::new(HashMap::new())),
        }
    }
}

#[async_trait]
impl StateStore for InMemoryStateStore {
    async fn save(
        &self,
        csrf_token: &str,
        state: StoredAuthorizationState,
    ) -> Result<(), AuthError> {
        self.states
            .write()
            .await
            .insert(csrf_token.to_string(), state);
        Ok(())
    }

    async fn load(&self, csrf_token: &str) -> Result<Option<StoredAuthorizationState>, AuthError> {
        Ok(self.states.read().await.get(csrf_token).cloned())
    }

    async fn delete(&self, csrf_token: &str) -> Result<(), AuthError> {
        self.states.write().await.remove(csrf_token);
        Ok(())
    }
}

/// HTTP client with OAuth 2.0 authorization
#[derive(Clone)]
#[non_exhaustive]
pub struct AuthClient<C> {
    pub http_client: C,
    pub auth_manager: Arc<Mutex<AuthorizationManager>>,
}

impl<C: std::fmt::Debug> std::fmt::Debug for AuthClient<C> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuthorizedClient")
            .field("http_client", &self.http_client)
            .field("auth_manager", &"...")
            .finish()
    }
}

impl<C> AuthClient<C> {
    /// Create a new authorized HTTP client
    pub fn new(http_client: C, auth_manager: AuthorizationManager) -> Self {
        Self {
            http_client,
            auth_manager: Arc::new(Mutex::new(auth_manager)),
        }
    }
}

impl<C> AuthClient<C> {
    pub fn get_access_token(&self) -> impl Future<Output = Result<String, AuthError>> + Send {
        let auth_manager = self.auth_manager.clone();
        async move { auth_manager.lock().await.get_access_token().await }
    }
}

/// Auth error
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum AuthError {
    #[error("OAuth authorization required")]
    AuthorizationRequired,

    #[error("OAuth authorization failed: {0}")]
    AuthorizationFailed(String),

    #[error("OAuth token exchange failed: {0}")]
    TokenExchangeFailed(String),

    /// The refresh attempt failed without a definitive refresh-token rejection.
    ///
    /// Callers may retry this error because it includes transient request and provider failures.
    #[error("OAuth token refresh failed: {0}")]
    TokenRefreshFailed(String),

    /// The authorization server definitively rejected the refresh token.
    #[error("OAuth refresh token was rejected: {0}")]
    TokenRefreshRejected(String),

    #[error("OAuth credential store failed: {0}")]
    CredentialStoreError(String),

    #[error("HTTP error: {0}")]
    HttpError(#[from] reqwest::Error),

    #[error("OAuth error: {0}")]
    OAuthError(String),

    #[error("Metadata error: {0}")]
    MetadataError(String),

    /// An OAuth discovery request failed before usable metadata could be read.
    #[error("OAuth metadata discovery failed for {url}")]
    DiscoveryRequestFailed {
        url: Url,
        #[source]
        source: OAuthHttpClientError,
    },

    /// A protected resource metadata document was invalid or did not describe this resource.
    #[error("Protected resource metadata at {url} is unusable: {reason}")]
    ProtectedResourceMetadataInvalid {
        url: Url,
        reason: Box<ProtectedResourceMetadataInvalidReason>,
    },

    /// Every authorization server advertised by protected resource metadata was unusable.
    #[error(
        "Protected resource metadata at {resource_metadata_url} names authorization servers {authorization_servers}, but none published usable metadata",
        authorization_servers = .authorization_servers.join(", ")
    )]
    AuthorizationServersUnavailable {
        resource_metadata_url: Url,
        authorization_servers: Vec<String>,
    },

    #[error("Authorization server does not support the required PKCE code challenge method (S256)")]
    PkceUnsupported,

    #[error("URL parse error: {0}")]
    UrlError(#[from] url::ParseError),

    #[error("No authorization support detected")]
    NoAuthorizationSupport,

    #[error("Internal error: {0}")]
    InternalError(String),

    #[error("Invalid token type: {0}")]
    InvalidTokenType(String),

    #[error("Token expired")]
    TokenExpired,

    #[error("Invalid scope: {0}")]
    InvalidScope(String),

    #[error("Registration failed: {0}")]
    RegistrationFailed(String),

    #[error("Insufficient scope: {required_scope}")]
    InsufficientScope {
        required_scope: String,
        upgrade_url: Option<String>,
    },

    #[error(
        "Authorization server issuer mismatch: expected {expected_issuer}, received {received_issuer}"
    )]
    AuthorizationServerMismatch {
        expected_issuer: String,
        received_issuer: String,
    },

    #[error("Authorization server response missing required issuer: expected {expected_issuer}")]
    AuthorizationServerMissingIssuer { expected_issuer: String },

    #[error("Client credentials error: {0}")]
    ClientCredentialsError(String),

    #[cfg(feature = "auth-client-credentials-jwt")]
    #[error("JWT signing error: {0}")]
    JwtSigningError(String),
}

/// The reason a protected resource metadata document is unusable.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum ProtectedResourceMetadataInvalidReason {
    /// The required `resource` member is absent.
    #[error("Protected resource metadata missing required resource field")]
    MissingResource,

    /// The `resource` member cannot be parsed as a URL.
    #[error("Protected resource metadata resource field is not a valid URL: {resource}")]
    ResourceNotAUrl { resource: String },

    /// The `resource` URL contains a fragment, which RFC 8707 does not permit.
    #[error(
        "Protected resource metadata resource does not permit fragment in URL as specified by RFC 8707"
    )]
    ResourceHasFragment { resource: Url },

    /// The `resource` member does not identify this resource.
    #[error(
        "Protected resource metadata resource mismatch: reference '{reference}', permitted '{permitted}'"
    )]
    ResourceMismatch { reference: Url, permitted: Url },

    /// The server advertised a document that contains no protected resource metadata fields.
    #[error("the document carries neither `resource` nor an authorization server reference")]
    NotAMetadataDocument,
}

/// oauth2 metadata
#[derive(Debug, Clone, Deserialize, Serialize, Default)]
#[non_exhaustive]
pub struct AuthorizationMetadata {
    pub authorization_endpoint: String,
    pub token_endpoint: String,
    pub registration_endpoint: Option<String>,
    pub issuer: Option<String>,
    pub jwks_uri: Option<String>,
    pub scopes_supported: Option<Vec<String>>,
    pub response_types_supported: Option<Vec<String>>,
    pub code_challenge_methods_supported: Option<Vec<String>>,
    // allow additional fields
    #[serde(flatten)]
    pub additional_fields: HashMap<String, serde_json::Value>,
}

/// How [`AuthorizationMetadata`] was obtained during discovery.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum AuthorizationMetadataSource {
    /// Discovered through RFC 9728 protected resource metadata.
    ProtectedResourceMetadata,
    /// Discovered through RFC 8414 / OpenID Connect metadata at the server's
    /// base URL.
    AuthorizationServerMetadata,
    /// Nothing was discovered; the endpoints were synthesized from the base
    /// URL (`/authorize`, `/token`, `/register`) for compatibility with the
    /// 2025-03-26 MCP spec's default-endpoint fallback. The server gave no
    /// evidence that it supports OAuth.
    ///
    /// [Newer MCP revisions] require metadata discovery and do not define an
    /// endpoint-synthesis fallback.
    ///
    /// [Newer MCP revisions]: https://modelcontextprotocol.io/specification/2026-07-28/basic/authorization/authorization-server-discovery#protected-resource-metadata-discovery-requirements
    LegacyEndpointFallback,
}

impl AuthorizationMetadataSource {
    /// Whether the metadata was actually published by the server, as opposed
    /// to synthesized by the client as a legacy compatibility fallback.
    pub fn is_discovered(self) -> bool {
        !matches!(self, Self::LegacyEndpointFallback)
    }
}

/// [`AuthorizationMetadata`] together with how it was resolved.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct AuthorizationMetadataResolution {
    pub metadata: AuthorizationMetadata,
    pub source: AuthorizationMetadataSource,
    /// What this resolution read from RFC 9728 protected resource metadata.
    /// `None` when the resource published no such document.
    pub protected_resource: Option<DiscoveredProtectedResource>,
}

/// The facts one resolution read from a resource's RFC 9728 protected resource
/// metadata document.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct DiscoveredProtectedResource {
    /// The document's `resource` identifier, as written. It can differ from the
    /// URL the manager was created with, and it is the value the manager sends
    /// as the RFC 8707 `resource` parameter.
    pub resource: String,
    /// The document's `scopes_supported`, before any scope selection. `None`
    /// when the document omits the member.
    pub scopes_supported: Option<Vec<String>>,
    /// The authorization server the document names whose metadata this
    /// resolution returned, as written, or resolved against the document's URL
    /// when written as a relative reference. `None` when the document names no
    /// authorization server, so the metadata came from somewhere else.
    pub authorization_server: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct ResourceServerMetadata {
    resource: Option<String>,
    authorization_server: Option<String>,
    authorization_servers: Option<Vec<String>>,
    scopes_supported: Option<Vec<String>>,
}

/// How a url that may hold protected resource metadata was arrived at, which
/// decides what a document that is not metadata means there.
#[derive(Debug, Clone, Copy)]
enum ResourceMetadataUrlOrigin {
    /// The resource itself named this url in the `resource_metadata` parameter
    /// of its `WWW-Authenticate` challenge.
    Advertised,
    /// The url was derived from the base url on the chance that the document is
    /// published there, or named by a challenge on such a url. Either way the
    /// run only guessed its way here.
    WellKnownGuess,
}

/// When discovery asks the resource endpoint itself for a `WWW-Authenticate`
/// challenge.
#[derive(Debug, Clone, Copy)]
enum ResourceProbe {
    /// Before the well-known locations: an authorization is about to start, and
    /// the challenge also carries the scope to request.
    First,
    /// Only when the well-known locations publish nothing: tokens are already
    /// held, so the challenge has no scope to add, and a Streamable HTTP
    /// endpoint rejects a GET that does not accept `text/event-stream`.
    LastResort,
}

/// Parameters extracted from WWW-Authenticate header
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct WWWAuthenticateParams {
    pub resource_metadata_url: Option<Url>,
    pub scope: Option<String>,
    pub error: Option<String>,
    pub error_description: Option<String>,
}

impl WWWAuthenticateParams {
    /// Parse a `WWW-Authenticate` header value, resolving a relative
    /// `resource_metadata` URL against `base_url`.
    pub fn parse(header: &str, base_url: &Url) -> Self {
        AuthorizationManager::extract_www_authenticate_params(header, base_url, false)
    }

    /// check if this is an insufficient_scope error
    pub fn is_insufficient_scope(&self) -> bool {
        self.error.as_deref() == Some("insufficient_scope")
    }

    /// check if this is an invalid_token error (expired/revoked)
    pub fn is_invalid_token(&self) -> bool {
        self.error.as_deref() == Some("invalid_token")
    }
}

/// oauth2 client config
#[derive(Clone)]
#[non_exhaustive]
pub struct OAuthClientConfig {
    pub client_id: String,
    pub client_secret: Option<String>,
    pub scopes: Vec<String>,
    pub redirect_uri: String,
    pub application_type: Option<String>,
}

impl std::fmt::Debug for OAuthClientConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OAuthClientConfig")
            .field("client_id", &self.client_id)
            .field(
                "client_secret",
                &self.client_secret.as_ref().map(|_| "[REDACTED]"),
            )
            .field("scopes", &self.scopes)
            .field("redirect_uri", &self.redirect_uri)
            .field("application_type", &self.application_type)
            .finish()
    }
}

impl OAuthClientConfig {
    pub fn new(client_id: impl Into<String>, redirect_uri: impl Into<String>) -> Self {
        Self {
            client_id: client_id.into(),
            client_secret: None,
            scopes: Vec::new(),
            redirect_uri: redirect_uri.into(),
            application_type: Some(DEFAULT_APPLICATION_TYPE.to_string()),
        }
    }

    pub fn with_client_secret(mut self, secret: impl Into<String>) -> Self {
        self.client_secret = Some(secret.into());
        self
    }

    pub fn with_scopes(mut self, scopes: Vec<String>) -> Self {
        self.scopes = scopes;
        self
    }

    /// Set the OIDC Dynamic Client Registration `application_type` (SEP-837), e.g. `"native"` or `"web"`
    pub fn with_application_type(mut self, application_type: impl Into<String>) -> Self {
        self.application_type = Some(application_type.into());
        self
    }
}

/// Declarative description of the client identity material available for an
/// authorization flow.
///
/// The [MCP authorization specification](https://modelcontextprotocol.io/specification/2026-07-28/basic/authorization/client-registration)
/// recommends that clients obtain a client ID using the following priority
/// order. [`OAuthState::start_authorization`] and [`AuthorizationSession::new`]
/// apply it internally:
///
/// 1. Pre-registered client information
///    ([`with_preregistered_client`](Self::with_preregistered_client)), when
///    the client already holds a `client_id` issued out of band
/// 2. Client ID Metadata Documents (SEP-991,
///    [`with_client_metadata_url`](Self::with_client_metadata_url)), when the
///    authorization server advertises `client_id_metadata_document_supported`
/// 3. Dynamic Client Registration as a fallback, when the authorization server
///    advertises a `registration_endpoint`
///
/// Provide whichever identity material the client has available; the SDK
/// selects the highest-priority mechanism the server supports.
///
/// ```rust,ignore
/// let request = AuthorizationRequest::new("http://localhost:8080/callback")
///     // Omit `with_scopes` to let the SDK auto-select scopes from server metadata.
///     // Used when the server supports CIMD and no pre-registered client is set.
///     .with_client_metadata_url("https://example.com/client-metadata.json")
///     // used for dynamic client registration as a last resort
///     .with_client_name("My MCP Client");
/// oauth_state.start_authorization(request).await?;
/// ```
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct AuthorizationRequest {
    /// Redirect URI for the authorization-code flow.
    pub redirect_uri: String,
    /// Scopes to request. When empty, the SDK uses the configured scope-selection policy.
    pub scopes: Vec<String>,
    /// Use initial-login scope selection when scopes are empty. Defaults to false.
    pub use_initial_scopes: bool,
    /// Human-readable client name, used for Dynamic Client Registration.
    pub client_name: Option<String>,
    /// Pre-registered client ID obtained from the authorization server out of
    /// band. When set, registration is skipped entirely.
    pub client_id: Option<String>,
    /// Client secret paired with the pre-registered [`client_id`](Self::client_id).
    pub client_secret: Option<String>,
    /// HTTPS URL of a Client ID Metadata Document (SEP-991). Used when the
    /// authorization server advertises `client_id_metadata_document_supported`
    /// and no pre-registered client is configured.
    pub client_metadata_url: Option<String>,
    /// OIDC Dynamic Client Registration `application_type` (SEP-837),
    /// e.g. `"native"` or `"web"`.
    pub application_type: Option<String>,
    /// `WWW-Authenticate` header value from a real request's 401 response.
    /// When set, discovery is seeded from the challenge (its
    /// `resource_metadata` URL and `scope` hint) instead of probing the
    /// server — the reactive discovery path.
    pub challenge: Option<String>,
}

impl AuthorizationRequest {
    /// Create a request for the given redirect URI. With no further identity
    /// material, authorization falls back to Dynamic Client Registration.
    pub fn new(redirect_uri: impl Into<String>) -> Self {
        Self {
            redirect_uri: redirect_uri.into(),
            scopes: Vec::new(),
            use_initial_scopes: false,
            client_name: None,
            client_id: None,
            client_secret: None,
            client_metadata_url: None,
            application_type: None,
            challenge: None,
        }
    }

    /// Opt into [`AuthorizationManager::select_initial_scopes`]. Nonempty explicit scopes take precedence.
    pub fn with_initial_scope_selection(mut self) -> Self {
        self.use_initial_scopes = true;
        self
    }

    /// Set the scopes to request. When not set, the SDK auto-selects scopes
    /// using its configured scope-selection policy.
    pub fn with_scopes<I, S>(mut self, scopes: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.scopes = scopes.into_iter().map(Into::into).collect();
        self
    }

    /// Set the client name used for Dynamic Client Registration.
    pub fn with_client_name(mut self, client_name: impl Into<String>) -> Self {
        self.client_name = Some(client_name.into());
        self
    }

    /// Use a client ID that was pre-registered with the authorization server
    /// out of band. This takes priority over every other mechanism.
    ///
    /// Pair with [`with_client_secret`](Self::with_client_secret) for
    /// confidential clients.
    pub fn with_preregistered_client(mut self, client_id: impl Into<String>) -> Self {
        self.client_id = Some(client_id.into());
        self
    }

    /// Set the client secret paired with a pre-registered client ID.
    ///
    /// Must be used together with
    /// [`with_preregistered_client`](Self::with_preregistered_client);
    /// authorization fails with [`AuthError::RegistrationFailed`] if a secret
    /// is provided without a client ID.
    pub fn with_client_secret(mut self, client_secret: impl Into<String>) -> Self {
        self.client_secret = Some(client_secret.into());
        self
    }

    /// Set the HTTPS URL of a Client ID Metadata Document (SEP-991). Used when
    /// the authorization server advertises support and no pre-registered
    /// client is configured.
    ///
    /// The URL is sent as the `client_id` exactly as written, so it must match
    /// the `client_id` in the hosted document. Any URL that is valid under
    /// draft-ietf-oauth-client-id-metadata-document-00 section 3 is accepted as
    /// written, including an uppercase host or an explicit `:443`. Authorization
    /// fails with [`AuthError::RegistrationFailed`] if the URL has a username or
    /// password, a fragment, a `.` or `..` path segment (`%2e` included) or an
    /// encoded slash (`%2f`, `%5c`) in its path.
    pub fn with_client_metadata_url(mut self, client_metadata_url: impl Into<String>) -> Self {
        self.client_metadata_url = Some(client_metadata_url.into());
        self
    }

    /// Set the OIDC Dynamic Client Registration `application_type` (SEP-837),
    /// e.g. `"native"` or `"web"`.
    pub fn with_application_type(mut self, application_type: impl Into<String>) -> Self {
        self.application_type = Some(application_type.into());
        self
    }

    /// Seed discovery from the `WWW-Authenticate` header value of a real
    /// request's 401 response instead of probing the server.
    pub fn with_challenge(mut self, www_authenticate: impl Into<String>) -> Self {
        self.challenge = Some(www_authenticate.into());
        self
    }
}

// add type aliases for oauth2 types
type OAuthErrorResponse = oauth2::StandardErrorResponse<oauth2::basic::BasicErrorResponseType>;

/// The token response returned by the authorization server after a successful OAuth 2.0 flow.
///
/// This is a [`StandardTokenResponse`] parameterised with [`VendorExtraTokenFields`], which means
/// it carries both the standard OAuth fields and
/// any vendor-specific fields the server may have included in the JSON response body.
///
/// # Accessing vendor-specific fields
///
/// Call [`extra_fields()`][OAuthTokenResponse::extra_fields] to obtain a reference to the
/// [`VendorExtraTokenFields`] wrapper, then index into its inner map.
pub type OAuthTokenResponse = StandardTokenResponse<VendorExtraTokenFields, BasicTokenType>;
type OAuthTokenIntrospection =
    oauth2::StandardTokenIntrospectionResponse<EmptyExtraTokenFields, BasicTokenType>;
type OAuthRevocableToken = oauth2::StandardRevocableToken;
type OAuthRevocationError = oauth2::StandardErrorResponse<oauth2::RevocationErrorResponseType>;
type OAuthClient = oauth2::Client<
    OAuthErrorResponse,
    OAuthTokenResponse,
    OAuthTokenIntrospection,
    OAuthRevocableToken,
    OAuthRevocationError,
    oauth2::EndpointSet,
    oauth2::EndpointNotSet,
    oauth2::EndpointNotSet,
    oauth2::EndpointNotSet,
    oauth2::EndpointSet,
>;
type Credentials = (String, Option<OAuthTokenResponse>);

/// OAuth 2.0 extension identifier for client credentials flow (SEP-1046)
pub const EXTENSION_OAUTH_CLIENT_CREDENTIALS: &str =
    "io.modelcontextprotocol/oauth-client-credentials";

/// JWT signing algorithm for private_key_jwt authentication (SEP-1046)
#[cfg(feature = "auth-client-credentials-jwt")]
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub enum JwtSigningAlgorithm {
    RS256,
    RS384,
    RS512,
    ES256,
    ES384,
}

#[cfg(feature = "auth-client-credentials-jwt")]
impl JwtSigningAlgorithm {
    fn to_jsonwebtoken_algorithm(self) -> jsonwebtoken::Algorithm {
        match self {
            JwtSigningAlgorithm::RS256 => jsonwebtoken::Algorithm::RS256,
            JwtSigningAlgorithm::RS384 => jsonwebtoken::Algorithm::RS384,
            JwtSigningAlgorithm::RS512 => jsonwebtoken::Algorithm::RS512,
            JwtSigningAlgorithm::ES256 => jsonwebtoken::Algorithm::ES256,
            JwtSigningAlgorithm::ES384 => jsonwebtoken::Algorithm::ES384,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            JwtSigningAlgorithm::RS256 => "RS256",
            JwtSigningAlgorithm::RS384 => "RS384",
            JwtSigningAlgorithm::RS512 => "RS512",
            JwtSigningAlgorithm::ES256 => "ES256",
            JwtSigningAlgorithm::ES384 => "ES384",
        }
    }
}

/// Configuration for OAuth 2.0 Client Credentials flow (SEP-1046)
///
/// This supports two authentication methods:
/// - `ClientSecret`: credentials sent in the request body
/// - `PrivateKeyJwt`: RFC 7523 signed JWT assertion (requires `auth-client-credentials-jwt` feature)
#[derive(Clone)]
#[non_exhaustive]
pub enum ClientCredentialsConfig {
    /// Client secret authentication (credentials in request body)
    ClientSecret {
        client_id: String,
        client_secret: String,
        scopes: Vec<String>,
        resource: Option<String>,
    },
    /// Private key JWT authentication (RFC 7523)
    #[cfg(feature = "auth-client-credentials-jwt")]
    PrivateKeyJwt {
        client_id: String,
        signing_key: Vec<u8>,
        signing_algorithm: JwtSigningAlgorithm,
        /// Overrides the authorization server issuer used for the JWT `aud` claim.
        ///
        /// This changes the `aud` claim only. To require a particular
        /// authorization server, see
        /// [`AuthorizationManager::set_expected_issuer`].
        token_endpoint_audience: Option<String>,
        scopes: Vec<String>,
        resource: Option<String>,
    },
}

impl std::fmt::Debug for ClientCredentialsConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ClientSecret {
                client_id,
                scopes,
                resource,
                ..
            } => f
                .debug_struct("ClientSecret")
                .field("client_id", client_id)
                .field("client_secret", &"<redacted>")
                .field("scopes", scopes)
                .field("resource", resource)
                .finish(),
            #[cfg(feature = "auth-client-credentials-jwt")]
            Self::PrivateKeyJwt {
                client_id,
                signing_algorithm,
                token_endpoint_audience,
                scopes,
                resource,
                ..
            } => f
                .debug_struct("PrivateKeyJwt")
                .field("client_id", client_id)
                .field("signing_key", &"<redacted>")
                .field("signing_algorithm", signing_algorithm)
                .field("token_endpoint_audience", token_endpoint_audience)
                .field("scopes", scopes)
                .field("resource", resource)
                .finish(),
        }
    }
}

#[cfg(feature = "auth-client-credentials-jwt")]
fn client_authentication_audience<'a>(
    metadata: &'a AuthorizationMetadata,
    configured_audience: Option<&'a str>,
) -> Result<&'a str, AuthError> {
    configured_audience
        .or(metadata.issuer.as_deref())
        .ok_or_else(|| {
            AuthError::ClientCredentialsError(
                "Authorization server metadata is missing the issuer required for private_key_jwt"
                    .to_string(),
            )
        })
}

#[cfg(feature = "auth-client-credentials-jwt")]
fn client_authentication_header(algorithm: JwtSigningAlgorithm) -> jsonwebtoken::Header {
    let mut header = jsonwebtoken::Header::new(algorithm.to_jsonwebtoken_algorithm());
    header.typ = Some("client-authentication+jwt".to_string());
    header
}

impl ClientCredentialsConfig {
    fn client_id(&self) -> &str {
        match self {
            ClientCredentialsConfig::ClientSecret { client_id, .. } => client_id,
            #[cfg(feature = "auth-client-credentials-jwt")]
            ClientCredentialsConfig::PrivateKeyJwt { client_id, .. } => client_id,
        }
    }

    fn scopes(&self) -> &[String] {
        match self {
            ClientCredentialsConfig::ClientSecret { scopes, .. } => scopes,
            #[cfg(feature = "auth-client-credentials-jwt")]
            ClientCredentialsConfig::PrivateKeyJwt { scopes, .. } => scopes,
        }
    }

    fn resource(&self) -> Option<&str> {
        match self {
            ClientCredentialsConfig::ClientSecret { resource, .. } => resource.as_deref(),
            #[cfg(feature = "auth-client-credentials-jwt")]
            ClientCredentialsConfig::PrivateKeyJwt { resource, .. } => resource.as_deref(),
        }
    }

    fn auth_method(&self) -> &str {
        match self {
            ClientCredentialsConfig::ClientSecret { .. } => "client_secret_post",
            #[cfg(feature = "auth-client-credentials-jwt")]
            ClientCredentialsConfig::PrivateKeyJwt { .. } => "private_key_jwt",
        }
    }
}

/// Configuration for scope upgrade behavior
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct ScopeUpgradeConfig {
    /// Maximum number of scope upgrade attempts before giving up
    pub max_upgrade_attempts: u32,
    /// Whether to automatically attempt scope upgrades on 403
    pub auto_upgrade: bool,
}

impl Default for ScopeUpgradeConfig {
    fn default() -> Self {
        Self {
            max_upgrade_attempts: 3,
            auto_upgrade: true,
        }
    }
}

#[derive(Default)]
struct InitialScopeState {
    /// Initial resource challenge only; None means the resource has not been observed yet.
    challenge_scopes: Option<Vec<String>>,
    /// Protected resource scopes from the current discovery, including an empty result.
    resource_scopes: Vec<String>,
}

/// oauth2 auth manager
pub struct AuthorizationManager {
    http_client: Arc<dyn OAuthHttpClient>,
    // Preserve legacy reqwest refresh behavior without weakening custom clients.
    refresh_redirect_policy: OAuthHttpRedirectPolicy,
    metadata: Option<AuthorizationMetadata>,
    oauth_client: Option<OAuthClient>,
    /// `issuer` of the metadata `oauth_client` was configured from, kept so
    /// later metadata changes don't alter which server the client stands for.
    client_issuer: Option<String>,
    /// Whether the metadata `oauth_client` was configured from advertises
    /// `authorization_response_iss_parameter_supported`.
    client_advertises_response_issuer: bool,
    /// Whether the authorization endpoint `oauth_client` was configured with
    /// is on another origin than its issuer.
    client_authorization_on_other_origin: bool,
    credential_store: Arc<dyn CredentialStore>,
    state_store: Arc<dyn StateStore>,
    base_url: Url,
    current_scopes: RwLock<Vec<String>>,
    scope_upgrade_attempts: RwLock<u32>,
    scope_upgrade_config: ScopeUpgradeConfig,
    /// scopes from the initial 401 WWW-Authenticate header, used by select_scopes()
    www_auth_scopes: RwLock<Vec<String>>,
    initial_scopes: RwLock<InitialScopeState>,
    /// scopes_supported from protected resource metadata (RFC 9728)
    resource_scopes: RwLock<Vec<String>>,
    /// resource indicator from protected resource metadata, used for RFC 8707 `resource`
    discovered_resource: RwLock<Option<String>>,
    /// OIDC Dynamic Client Registration `application_type` (SEP-837)
    application_type: Option<String>,
    allow_missing_issuer: bool,
    allow_missing_response_issuer: bool,
    /// Issuer the caller expects the authorization server metadata to name.
    /// `None` accepts whichever authorization server discovery finds.
    expected_issuer: Option<String>,
    allow_private_metadata_addresses: bool,
    /// Scopes the caller asked to send on refresh. `None` omits the parameter.
    refresh_scopes: Option<Vec<String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ClientRegistrationRequest {
    pub client_name: String,
    pub redirect_uris: Vec<String>,
    pub grant_types: Vec<String>,
    pub token_endpoint_auth_method: String,
    pub response_types: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub application_type: Option<String>,
}

/// An authorization server's answer to a Dynamic Client Registration request
/// (RFC 7591), as parsed.
#[derive(Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ClientRegistrationResponse {
    pub client_id: String,
    pub client_secret: Option<String>,
    pub client_name: Option<String>,
    pub redirect_uris: Vec<String>,
    // allow additional fields
    #[serde(flatten)]
    pub additional_fields: HashMap<String, serde_json::Value>,
}

impl std::fmt::Debug for ClientRegistrationResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Other members can be credentials too, such as `registration_access_token`,
        // so only their names are printed.
        let mut additional_field_names: Vec<&String> = self.additional_fields.keys().collect();
        additional_field_names.sort();

        f.debug_struct("ClientRegistrationResponse")
            .field("client_id", &self.client_id)
            .field(
                "client_secret",
                &self.client_secret.as_ref().map(|_| "[REDACTED]"),
            )
            .field("client_name", &self.client_name)
            .field("redirect_uris", &self.redirect_uris)
            .field("additional_fields", &additional_field_names)
            .finish()
    }
}

impl ClientRegistrationResponse {
    pub fn new(client_id: impl Into<String>, redirect_uris: Vec<String>) -> Self {
        Self {
            client_id: client_id.into(),
            client_secret: None,
            client_name: None,
            redirect_uris,
            additional_fields: HashMap::new(),
        }
    }
}

/// SEP-991: URL-based Client IDs
/// Validate that the client_id is a valid URL with https scheme and non-root pathname
fn is_https_url(value: &str) -> bool {
    Url::parse(value)
        .ok()
        .map(|url| url.scheme() == "https" && url.path() != "/" && url.host_str().is_some())
        .unwrap_or(false)
}

/// Validate a Client ID Metadata Document URL before it is sent as the `client_id`.
/// On top of [`is_https_url`], draft-ietf-oauth-client-id-metadata-document-00
/// section 3 forbids a username or password, a fragment and `.` or `..` path
/// segments. It does not require a normalized URL, and the `client_id` is sent
/// as written, so these are checked on the URL as written: parsing drops an
/// empty userinfo and removes dot segments.
fn is_client_id_metadata_url(value: &str) -> bool {
    // Parsing strips or rewrites these, which could hide a forbidden part
    // (`/.<TAB>./` parses as `/../`, `\` as `/`).
    if value.bytes().any(|b| b <= b' ' || b == 0x7f || b == b'\\') {
        return false;
    }
    let rest = match value.get(..8) {
        Some(prefix) if prefix.eq_ignore_ascii_case("https://") => &value[8..],
        _ => return false,
    };
    let (authority, path) = rest.split_at(rest.find(['/', '?', '#']).unwrap_or(rest.len()));
    let path = path
        .split('?')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    is_https_url(value)
        && !authority.is_empty()
        && !authority.contains('@')
        && !value.contains('#')
        // a server that decodes `%2f` or `%5c` before resolving the path would
        // see them as separators
        && !path.contains("%2f")
        && !path.contains("%5c")
        && path
            .split('/')
            .all(|segment| !matches!(segment.replace("%2e", ".").as_str(), "." | ".."))
}

#[cfg(feature = "auth-client-credentials-jwt")]
fn is_allowed_client_credentials_endpoint(resource: &Url, token_endpoint: &Url) -> bool {
    token_endpoint.scheme() == "https"
        || (token_endpoint.scheme() == "http"
            && resource
                .host()
                .is_some_and(AuthorizationManager::is_loopback_metadata_host)
            && token_endpoint
                .host()
                .is_some_and(AuthorizationManager::is_loopback_metadata_host))
}

impl AuthorizationManager {
    fn is_http_url(url: &Url) -> bool {
        matches!(url.scheme(), "http" | "https") && url.host_str().is_some()
    }

    fn is_same_origin(base: &Url, candidate: &Url) -> bool {
        base.scheme() == candidate.scheme()
            && base
                .host_str()
                .zip(candidate.host_str())
                .is_some_and(|(base, candidate)| base.eq_ignore_ascii_case(candidate))
            && base.port_or_known_default() == candidate.port_or_known_default()
    }

    fn is_disallowed_metadata_ipv4(addr: Ipv4Addr) -> bool {
        let octets = addr.octets();
        addr.is_private()
            || addr.is_loopback()
            || addr.is_link_local()
            || addr.is_broadcast()
            || addr.is_unspecified()
            || addr.is_multicast()
            || octets[0] == 0
            || (octets[0] == 100 && (64..=127).contains(&octets[1]))
            || (octets[0] == 198 && matches!(octets[1], 18 | 19))
    }

    /// Returns the IPv4 address embedded by IPv4-mapped, IPv4-compatible,
    /// NAT64 (`64:ff9b::/96`) and 6to4 (`2002::/16`) addresses. Teredo and
    /// local-use NAT64 addresses are blocked outright instead.
    fn embedded_ipv4(addr: Ipv6Addr) -> Option<Ipv4Addr> {
        let [a, b, c, d, e, f, g, h] = addr.segments();
        let low = Ipv4Addr::from((u32::from(g) << 16) | u32::from(h));
        match [a, b, c, d, e, f] {
            [0, 0, 0, 0, 0, 0xffff] | [0x64, 0xff9b, 0, 0, 0, 0] => Some(low),
            [0, 0, 0, 0, 0, 0] if !addr.is_loopback() && !addr.is_unspecified() => Some(low),
            [0x2002, ..] => Some(Ipv4Addr::from((u32::from(b) << 16) | u32::from(c))),
            _ => None,
        }
    }

    fn is_disallowed_metadata_ipv6(addr: Ipv6Addr) -> bool {
        if let Some(embedded) = Self::embedded_ipv4(addr) {
            return Self::is_disallowed_metadata_ipv4(embedded);
        }

        let segments = addr.segments();
        addr.is_loopback()
            || addr.is_unspecified()
            || addr.is_multicast()
            || (segments[0] & 0xffc0) == 0xfe80
            || (segments[0] & 0xfe00) == 0xfc00
            || segments[..2] == [0x2001, 0]
            || segments[..3] == [0x64, 0xff9b, 1]
    }

    fn is_disallowed_metadata_hostname(host: &str) -> bool {
        matches!(host, "localhost")
            || host.ends_with(".localhost")
            || CLOUD_METADATA_HOSTS.contains(&host)
    }

    fn is_disallowed_metadata_host(host: Host<&str>) -> bool {
        match host {
            Host::Domain(domain) => Self::is_disallowed_metadata_hostname(
                &domain.trim_end_matches('.').to_ascii_lowercase(),
            ),
            Host::Ipv4(addr) => Self::is_disallowed_metadata_ipv4(addr),
            Host::Ipv6(addr) => Self::is_disallowed_metadata_ipv6(addr),
        }
    }

    fn is_loopback_metadata_host(host: Host<&str>) -> bool {
        match host {
            Host::Domain(domain) => {
                let domain = domain.trim_end_matches('.').to_ascii_lowercase();
                domain == "localhost" || domain.ends_with(".localhost")
            }
            Host::Ipv4(addr) => addr.is_loopback(),
            Host::Ipv6(addr) => addr.is_loopback(),
        }
    }

    fn is_allowed_metadata_url(base_url: &Url, url: &Url, allow_private: bool) -> bool {
        if !Self::is_http_url(url) {
            return false;
        }

        let Some(host) = url.host() else {
            return false;
        };

        if !Self::is_disallowed_metadata_host(host.clone()) {
            return true;
        }

        let class = match host {
            Host::Ipv4(addr) => Some(metadata_resolver::AddressClass::of(addr.into())),
            Host::Ipv6(addr) => Some(metadata_resolver::AddressClass::of(addr.into())),
            Host::Domain(_) => None,
        };
        if allow_private && class == Some(metadata_resolver::AddressClass::Private) {
            return true;
        }

        base_url.host().is_some_and(Self::is_loopback_metadata_host)
            && Self::is_loopback_metadata_host(host)
    }

    /// Accepts the resource's own origin, or any URL the metadata host policy allows.
    fn resolve_resource_metadata_url(
        value: &str,
        base_url: &Url,
        allow_private: bool,
    ) -> Option<Url> {
        let value = value.trim();
        if value.is_empty() {
            debug!("ignoring empty resource_metadata value");
            return None;
        }

        let url = match Url::parse(value).or_else(|_| base_url.join(value)) {
            Ok(url) => url,
            Err(error) => {
                debug!("failed to parse resource metadata value `{value}` as URL: {error}");
                return None;
            }
        };

        if Self::is_http_url(&url) && Self::is_same_origin(base_url, &url) {
            return Some(url);
        }
        if base_url.scheme() == "https" && url.scheme() != "https" {
            warn!("rejecting resource metadata URL `{url}`: downgrades `{base_url}` from https");
            return None;
        }
        if Self::is_allowed_metadata_url(base_url, &url, allow_private) {
            Some(url)
        } else {
            warn!(
                "rejecting resource metadata URL `{url}`: not same-origin with `{base_url}` and not an allowed metadata host"
            );
            None
        }
    }

    fn well_known_paths(base_path: &str, resource: &str) -> Vec<String> {
        let trimmed = base_path.trim_start_matches('/').trim_end_matches('/');
        let mut candidates = Vec::new();

        let mut push_candidate = |candidate: String| {
            if !candidates.contains(&candidate) {
                candidates.push(candidate);
            }
        };

        let canonical = format!("/.well-known/{resource}");

        if trimmed.is_empty() {
            push_candidate(canonical);
            return candidates;
        }

        // This follows the RFC 8414 recommendation for well-known URI discovery
        push_candidate(format!("{canonical}/{trimmed}"));
        // This is a common pattern used by some identity providers
        push_candidate(format!("/{trimmed}/.well-known/{resource}"));
        // The canonical path should always be the last fallback
        push_candidate(canonical);

        candidates
    }

    /// Create an auth manager with the SDK's default HTTP client.
    ///
    /// A host named by discovered metadata may resolve to a loopback or private
    /// address only when the base URL names one of the same class: `localhost`
    /// or a loopback or private IP literal. Link-local and other reserved
    /// addresses are always rejected. Hosts of proxies set through
    /// `HTTP_PROXY`, `HTTPS_PROXY` or `ALL_PROXY` are not filtered. Use
    /// [`AuthorizationManager::new_allowing_private_addresses`] for deployments
    /// whose authorization server is reached at a private address.
    pub async fn new<U: IntoUrl>(base_url: U) -> Result<Self, AuthError> {
        let base_url = base_url.into_url()?;
        let resolver = metadata_resolver::MetadataAddressResolver::new(&base_url);
        Self::new_filtered(base_url, resolver).await
    }

    /// Like [`AuthorizationManager::new`], but hosts named by discovered
    /// metadata may also be private addresses, such as an authorization server
    /// at `sso.corp` resolving to `10.0.0.9`. Loopback addresses still need a
    /// loopback base URL, and link-local and other reserved addresses stay
    /// rejected.
    pub async fn new_allowing_private_addresses<U: IntoUrl>(
        base_url: U,
    ) -> Result<Self, AuthError> {
        let base_url = base_url.into_url()?;
        let resolver =
            metadata_resolver::MetadataAddressResolver::new(&base_url).allowing_private_addresses();
        let mut manager = Self::new_filtered(base_url, resolver).await?;
        manager.allow_private_metadata_addresses = true;
        Ok(manager)
    }

    async fn new_filtered(
        base_url: Url,
        resolver: metadata_resolver::MetadataAddressResolver,
    ) -> Result<Self, AuthError> {
        Self::new_inner(
            base_url,
            Arc::new(ReqwestOAuthHttpClient::with_resolver(Arc::new(resolver))?),
            OAuthHttpRedirectPolicy::Stop,
        )
        .await
    }

    /// Create an auth manager with a client used for every OAuth HTTP operation.
    ///
    /// The client's own network policy decides which resolved addresses it
    /// connects to; the SDK checks only the host strings of discovered URLs.
    /// Use [`OAuthAddressPolicy`] to apply the default client's address checks.
    pub async fn new_with_oauth_http_client<U: IntoUrl>(
        base_url: U,
        http_client: Arc<dyn OAuthHttpClient>,
    ) -> Result<Self, AuthError> {
        Self::new_inner(base_url, http_client, OAuthHttpRedirectPolicy::Stop).await
    }

    async fn new_inner<U: IntoUrl>(
        base_url: U,
        http_client: Arc<dyn OAuthHttpClient>,
        refresh_redirect_policy: OAuthHttpRedirectPolicy,
    ) -> Result<Self, AuthError> {
        let base_url = base_url.into_url()?;

        let manager = Self {
            http_client,
            refresh_redirect_policy,
            metadata: None,
            oauth_client: None,
            client_issuer: None,
            client_advertises_response_issuer: false,
            client_authorization_on_other_origin: false,
            credential_store: Arc::new(InMemoryCredentialStore::new()),
            state_store: Arc::new(InMemoryStateStore::new()),
            base_url,
            current_scopes: RwLock::new(Vec::new()),
            scope_upgrade_attempts: RwLock::new(0),
            scope_upgrade_config: ScopeUpgradeConfig::default(),
            www_auth_scopes: RwLock::new(Vec::new()),
            initial_scopes: RwLock::new(InitialScopeState::default()),
            resource_scopes: RwLock::new(Vec::new()),
            discovered_resource: RwLock::new(None),
            application_type: Some(DEFAULT_APPLICATION_TYPE.to_string()),
            allow_missing_issuer: false,
            allow_missing_response_issuer: false,
            expected_issuer: None,
            allow_private_metadata_addresses: false,
            refresh_scopes: None,
        };

        Ok(manager)
    }

    /// Set the scope upgrade configuration
    pub fn set_scope_upgrade_config(&mut self, config: ScopeUpgradeConfig) {
        self.scope_upgrade_config = config;
    }

    /// Set the scopes to include on a refresh-token request.
    ///
    /// RFC 6749 §6 makes `scope` optional. Refresh omits it unless the caller
    /// sets one here, so providers that require `scope` on refresh (e.g. Azure
    /// AD v2) must call this. Earlier releases always sent the granted scopes.
    ///
    /// Only scopes from the original grant are sent. If none of the scopes set
    /// here are in the original grant, refresh fails with
    /// [`AuthError::TokenRefreshFailed`] instead of omitting `scope`, because
    /// omitting it would return the full original grant. An empty list omits
    /// the parameter again.
    ///
    /// Use scope values as they appear in the token response, not as
    /// requested: Azure, for example, expands `.default` into concrete scopes
    /// and omits `offline_access`, so those requested values never match.
    pub fn set_refresh_scopes<I, S>(&mut self, scopes: I)
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.refresh_scopes = Some(scopes.into_iter().map(Into::into).collect());
    }

    /// Configure whether authorization server metadata discovery tolerates a
    /// missing `issuer` field.
    ///
    /// The default is `false`, enforcing the RFC 8414/OIDC requirement that
    /// discovered metadata include `issuer` whenever the expected issuer can be
    /// derived from the discovery URL. Set this to `true` only for compatibility
    /// with authorization servers that return incomplete metadata.
    ///
    /// Metadata without an `issuer` is still refused once
    /// [`Self::set_expected_issuer`] is set, because there is no issuer to
    /// compare with the expected one.
    ///
    /// This covers the `issuer` field of the metadata. For the `iss`
    /// parameter of the authorization callback, see
    /// [`Self::set_allow_missing_response_issuer`].
    pub fn set_allow_missing_issuer(&mut self, allow: bool) {
        self.allow_missing_issuer = allow;
    }

    /// Configure whether an authorization callback without the RFC 9207 `iss`
    /// parameter is accepted from an authorization server whose authorization
    /// endpoint is on another origin than its issuer, or than its token
    /// endpoint when the metadata names no issuer.
    ///
    /// The default is `false`: only `iss` ties a code from such an endpoint to
    /// the issuer, so the callback fails with
    /// [`AuthError::AuthorizationServerMissingIssuer`], or with
    /// [`AuthError::AuthorizationFailed`] when the metadata names no issuer.
    /// Set this to `true` only
    /// for compatibility with an authorization server that serves its
    /// authorization endpoint on another origin and does not send `iss`.
    ///
    /// This covers the `iss` parameter of the authorization callback, not the
    /// `issuer` field of the metadata, which [`Self::set_allow_missing_issuer`]
    /// covers. A callback is still refused when its `iss` is not the issuer,
    /// and when it has none and the metadata advertises
    /// `authorization_response_iss_parameter_supported`.
    ///
    /// Call this before [`Self::get_authorization_url`]. Turning it on does not
    /// relax an authorization URL created earlier; turning it off applies to
    /// it too.
    pub fn set_allow_missing_response_issuer(&mut self, allow: bool) {
        self.allow_missing_response_issuer = allow;
    }

    /// Set the issuer of the authorization server this client expects to use.
    ///
    /// By default the manager uses whichever authorization server discovery
    /// finds for the resource. Call this when the application already knows
    /// which authorization server protects the resource, for example because
    /// its client ID or client secret was registered there. Authorization
    /// server metadata is then used only when its `issuer` is this value:
    ///
    /// - [`Self::resolve_metadata`], [`Self::resolve_metadata_from_challenge`]
    ///   and [`Self::initialize_from_store`] return
    ///   [`AuthError::AuthorizationServerMismatch`] when discovery finds another
    ///   issuer, and [`AuthError::AuthorizationServerMissingIssuer`] when the
    ///   metadata names none. Metadata names no issuer when it is the legacy
    ///   endpoint fallback, or when the server omits `issuer` and
    ///   [`Self::set_allow_missing_issuer`] tolerates that.
    /// - [`Self::configure_client`], [`Self::configure_client_id`],
    ///   [`Self::configure_client_credentials`], [`Self::register_client`] and
    ///   the private key JWT exchange of [`Self::exchange_client_credentials`]
    ///   return the same errors for metadata passed to [`Self::set_metadata`].
    ///   So does [`Self::initialize_from_store`], before it changes any
    ///   stored credentials.
    ///
    /// The value is compared with the metadata's `issuer` as a string, so pass
    /// the issuer exactly as the authorization server publishes it. Only a
    /// trailing slash on an issuer without a path is ignored. When a resource
    /// names several authorization servers, discovery keeps the first one that
    /// publishes metadata and compares its issuer with this value. It does not
    /// go on to look for a listed server whose metadata names this issuer.
    ///
    /// Call this before metadata is resolved or set. It returns an error once
    /// the manager holds metadata, so that every OAuth client the manager
    /// configures has been compared with the expected issuer.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use rmcp::transport::auth::AuthorizationManager;
    ///
    /// # async fn resolve() -> Result<(), Box<dyn std::error::Error>> {
    /// let mut manager = AuthorizationManager::new("https://mcp.example.com").await?;
    /// manager.set_expected_issuer("https://auth.example.com")?;
    ///
    /// // an error unless discovery leads to https://auth.example.com
    /// let resolution = manager.resolve_metadata().await?;
    /// manager.set_metadata(resolution.metadata);
    /// # Ok(())
    /// # }
    /// ```
    pub fn set_expected_issuer(&mut self, issuer: impl Into<String>) -> Result<(), AuthError> {
        if self.metadata.is_some() {
            return Err(AuthError::InternalError(
                "Expected issuer must be set before authorization server metadata".to_string(),
            ));
        }
        self.expected_issuer = Some(issuer.into());
        Ok(())
    }

    /// Set a custom credential store
    ///
    /// This allows you to provide your own implementation of credential storage,
    /// such as file-based storage, keychain integration, or database storage.
    /// This should be called before any operations that need credentials.
    pub fn set_credential_store<S: CredentialStore + 'static>(&mut self, store: S) {
        self.credential_store = Arc::new(store);
    }

    /// Set a custom state store for OAuth2 authorization flow state
    ///
    /// This should be called before initiating the authorization flow.
    pub fn set_state_store<S: StateStore + 'static>(&mut self, store: S) {
        self.state_store = Arc::new(store);
    }

    /// Set OAuth2 authorization metadata
    ///
    /// This should be called with
    /// [`AuthorizationMetadataResolution::metadata`] after
    /// [`Self::resolve_metadata`] and before creating an
    /// [`AuthorizationSession`].
    ///
    /// A client that is already configured keeps the authorization server it
    /// was configured for, so an authorization callback is still checked
    /// against that server's issuer. Call [`Self::configure_client`] again to
    /// use the new metadata.
    pub fn set_metadata(&mut self, metadata: AuthorizationMetadata) {
        self.metadata = Some(metadata);
    }

    /// Initialize from stored credentials if available
    ///
    /// This will load credentials from the credential store and configure
    /// the client if credentials are found. Stored tokens are kept only when
    /// [`StoredCredentials::issuer`] is the current authorization server's
    /// `issuer`, or its token endpoint when its metadata has no `issuer`.
    /// Otherwise, including when no server is recorded, the credentials are
    /// cleared; a client ID that is a metadata URL is kept without its tokens.
    /// Returns `false` when credentials are absent or discarded.
    ///
    /// Metadata is read from the well-known locations first. The resource
    /// endpoint is asked for a challenge only when they publish nothing.
    pub async fn initialize_from_store(&mut self) -> Result<bool, AuthError> {
        if let Some(stored) = self.credential_store.load().await?
            && stored.token_response.is_some()
        {
            if self.metadata.is_none() {
                let resolution = self
                    .resolve_metadata_with(None, ResourceProbe::LastResort)
                    .await?;
                self.metadata = Some(resolution.metadata);
            } else if let Some(metadata) = self.metadata.as_ref() {
                // Metadata passed to set_metadata skipped the check that
                // discovery makes, so make it before the store changes.
                self.check_expected_issuer(metadata)?;
            }

            let same_server = self.metadata.as_ref().is_some_and(|metadata| {
                stored.recorded_for(metadata.issuer.as_deref(), &metadata.token_endpoint)
                    == Some(true)
            });
            if !same_server {
                let current_issuer = self.metadata_issuer();
                if is_https_url(&stored.client_id) {
                    // A CIMD client ID is the client's metadata URL, so it is
                    // portable across authorization servers — but the tokens
                    // were minted by another AS and must not be reused.
                    tracing::warn!(
                        stored_issuer = ?stored.issuer,
                        ?current_issuer,
                        "stored credentials are not recorded for the current authorization server; discarding tokens but keeping portable CIMD client ID"
                    );
                    self.credential_store
                        .save(
                            StoredCredentials::new(stored.client_id.clone(), None, vec![], None)
                                .with_issuer(self.metadata_server()),
                        )
                        .await?;
                    self.configure_client_id(&stored.client_id)?;
                    return Ok(false);
                }

                tracing::warn!(
                    stored_issuer = ?stored.issuer,
                    ?current_issuer,
                    "stored credentials are not recorded for the current authorization server; clearing them"
                );
                self.credential_store.clear().await?;
                return Ok(false);
            }

            self.configure_client_id(&stored.client_id)?;
            return Ok(true);
        }
        Ok(false)
    }

    /// Use a caller-configured `reqwest::Client` for every OAuth HTTP operation,
    /// preserving all of its settings (proxy, TLS, timeout, default headers).
    ///
    /// The same client is reused for all requests, so its own redirect policy applies
    /// and [`OAuthHttpRedirectPolicy::Stop`] is not enforced for token operations.
    /// Callers needing strict no-redirect handling should pass a custom
    /// [`OAuthHttpClient`] to [`AuthorizationManager::new_with_oauth_http_client`].
    ///
    /// The client's own DNS resolver is used, so resolved addresses are not
    /// filtered as they are by [`AuthorizationManager::new`].
    pub fn with_client(&mut self, http_client: ReqwestClient) -> Result<(), AuthError> {
        // One client for both modes: a built reqwest::Client can't be rebuilt as a
        // no-redirect variant without dropping the caller's configuration.
        self.http_client = Arc::new(ReqwestOAuthHttpClient {
            follow_redirects: http_client.clone(),
            stop_redirects: http_client,
            address_policy: None,
        });
        self.refresh_redirect_policy = OAuthHttpRedirectPolicy::Follow;
        Ok(())
    }

    /// Resolve OAuth 2.0 metadata and report how it was obtained.
    ///
    /// Discovery follows SEP-985: protected resource metadata first, then
    /// direct OAuth 2.0 Authorization Server Metadata or OpenID Connect
    /// Discovery. When discovery finds nothing, the result contains legacy
    /// default endpoints derived from the base URL and
    /// [`AuthorizationMetadataSource::LegacyEndpointFallback`].
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use rmcp::transport::auth::{AuthorizationManager, AuthorizationMetadataSource};
    ///
    /// # async fn resolve() -> Result<(), Box<dyn std::error::Error>> {
    /// let mut manager = AuthorizationManager::new("https://mcp.example.com").await?;
    /// let resolution = manager.resolve_metadata().await?;
    ///
    /// if resolution.source == AuthorizationMetadataSource::LegacyEndpointFallback {
    ///     println!("the server did not publish OAuth metadata");
    /// }
    ///
    /// manager.set_metadata(resolution.metadata);
    /// # Ok(())
    /// # }
    /// ```
    pub async fn resolve_metadata(&self) -> Result<AuthorizationMetadataResolution, AuthError> {
        self.resolve_metadata_from_challenge(None).await
    }

    /// Resolve authorization server metadata starting from the
    /// `WWW-Authenticate` challenge of a real request's 401 response — the
    /// reactive discovery path, matching the TypeScript and Python SDKs.
    ///
    /// Seeds scope selection with the challenge's `scope` hint and prefers
    /// the challenge's `resource_metadata` URL; falls back to ordinary metadata
    /// discovery when the challenge is `None` or carries no usable metadata pointer.
    pub async fn resolve_metadata_from_challenge(
        &self,
        www_authenticate: Option<&str>,
    ) -> Result<AuthorizationMetadataResolution, AuthError> {
        self.resolve_metadata_with(www_authenticate, ResourceProbe::First)
            .await
    }

    async fn resolve_metadata_with(
        &self,
        www_authenticate: Option<&str>,
        probe: ResourceProbe,
    ) -> Result<AuthorizationMetadataResolution, AuthError> {
        let resolution = self.resolve_metadata_inner(www_authenticate, probe).await?;
        self.check_expected_issuer(&resolution.metadata)?;
        Ok(resolution)
    }

    async fn resolve_metadata_inner(
        &self,
        www_authenticate: Option<&str>,
        probe: ResourceProbe,
    ) -> Result<AuthorizationMetadataResolution, AuthError> {
        *self.initial_scopes.write().await = InitialScopeState::default();

        let mut protected_resource = None;

        if let Some(www_authenticate) = www_authenticate {
            let params = Self::extract_www_authenticate_params(
                www_authenticate,
                &self.base_url,
                self.allow_private_metadata_addresses,
            );
            self.record_initial_challenge_scope(Some(&params)).await;
            self.record_challenge_scope(&params).await;

            if let Some(resource_metadata_url) = &params.resource_metadata_url
                && let Some((resource, metadata)) = self
                    .discover_oauth_server_from_resource_metadata_url(resource_metadata_url)
                    .await?
            {
                protected_resource = Some(resource);
                if let Some(metadata) = metadata {
                    return Ok(AuthorizationMetadataResolution {
                        metadata,
                        source: AuthorizationMetadataSource::ProtectedResourceMetadata,
                        protected_resource,
                    });
                }
            }
        }

        if let Some((resource, metadata)) = self
            .discover_oauth_server_via_resource_metadata(probe)
            .await?
        {
            protected_resource = Some(resource);
            if let Some(metadata) = metadata {
                return Ok(AuthorizationMetadataResolution {
                    metadata,
                    source: AuthorizationMetadataSource::ProtectedResourceMetadata,
                    protected_resource,
                });
            }
        }

        if let Some(metadata) = self.try_discover_oauth_server(&self.base_url, None).await? {
            return Ok(AuthorizationMetadataResolution {
                metadata,
                source: AuthorizationMetadataSource::AuthorizationServerMetadata,
                protected_resource,
            });
        }

        debug!("falling back to legacy OAuth endpoints derived from the base URL");
        Ok(AuthorizationMetadataResolution {
            metadata: Self::legacy_authorization_metadata(&self.base_url),
            source: AuthorizationMetadataSource::LegacyEndpointFallback,
            protected_resource,
        })
    }

    async fn record_initial_challenge_scope(&self, params: Option<&WWWAuthenticateParams>) {
        let mut initial_scopes = self.initial_scopes.write().await;
        if initial_scopes.challenge_scopes.is_none() {
            initial_scopes.challenge_scopes = Some(
                params
                    .and_then(|params| params.scope.as_deref())
                    .map(|scope| scope.split_whitespace().map(str::to_string).collect())
                    .unwrap_or_default(),
            );
        }
    }

    /// Store a challenge's `scope` hint for later scope selection.
    async fn record_challenge_scope(&self, params: &WWWAuthenticateParams) {
        let Some(scope) = &params.scope else {
            return;
        };
        let scopes: Vec<String> = scope.split_whitespace().map(str::to_string).collect();
        if scopes.is_empty() {
            return;
        }
        debug!("WWW-Authenticate challenge contains scope: {scope}");
        *self.www_auth_scopes.write().await = scopes;
    }

    fn legacy_authorization_metadata(base_url: &Url) -> AuthorizationMetadata {
        let endpoint = |path: &str| {
            let mut url = base_url.clone();
            url.set_query(None);
            url.set_fragment(None);
            url.set_path(path);
            url.to_string()
        };

        AuthorizationMetadata {
            authorization_endpoint: endpoint("/authorize"),
            token_endpoint: endpoint("/token"),
            registration_endpoint: Some(endpoint("/register")),
            ..Default::default()
        }
    }

    /// get client id and credentials
    pub async fn get_credentials(&self) -> Result<Credentials, AuthError> {
        let client_id = self
            .oauth_client
            .as_ref()
            .ok_or_else(|| AuthError::InternalError("OAuth client not configured".to_string()))?
            .client_id();

        let stored = self.credential_store.load().await?;
        let token_response = stored.and_then(|s| s.token_response);

        Ok((client_id.to_string(), token_response))
    }

    /// configure oauth2 client with client credentials
    pub fn configure_client(&mut self, config: OAuthClientConfig) -> Result<(), AuthError> {
        let metadata = self
            .metadata
            .as_ref()
            .ok_or(AuthError::NoAuthorizationSupport)?;
        self.check_expected_issuer(metadata)?;

        // SEP-837: only override application_type when the config sets one
        if let Some(application_type) = &config.application_type {
            self.application_type = Some(application_type.clone());
        }

        let auth_url = AuthUrl::new(metadata.authorization_endpoint.clone())
            .map_err(|e| AuthError::OAuthError(format!("Invalid authorization URL: {}", e)))?;

        let token_url = TokenUrl::new(metadata.token_endpoint.clone())
            .map_err(|e| AuthError::OAuthError(format!("Invalid token URL: {}", e)))?;

        // A code from an authorization endpoint on another origin than the issuer
        // can only be tied to the issuer by the callback's `iss` (RFC 9207).
        let authorization_on_other_origin = !Self::authorization_endpoint_shares_origin(
            auth_url.url(),
            metadata.issuer.as_deref(),
            token_url.url(),
        );

        let client_id = ClientId::new(config.client_id);
        let redirect_url = RedirectUrl::new(config.redirect_uri.clone())
            .map_err(|e| AuthError::OAuthError(format!("Invalid re URL: {}", e)))?;

        let mut client_builder: OAuthClient = oauth2::Client::new(client_id.clone())
            .set_auth_uri(auth_url)
            .set_token_uri(token_url)
            .set_redirect_uri(redirect_url);

        if let Some(secret) = config.client_secret {
            client_builder = client_builder.set_client_secret(ClientSecret::new(secret));
        }

        let uses_secret_post = metadata
            .additional_fields
            .get("token_endpoint_auth_methods_supported")
            .and_then(|v| v.as_array())
            .map(|arr| {
                let has_basic = arr
                    .iter()
                    .any(|m| m.as_str() == Some("client_secret_basic"));
                let has_post = arr.iter().any(|m| m.as_str() == Some("client_secret_post"));
                has_post && !has_basic
            })
            .unwrap_or(false);

        if uses_secret_post {
            client_builder = client_builder.set_auth_type(AuthType::RequestBody);
        }

        self.client_issuer = metadata.issuer.clone();
        self.client_advertises_response_issuer = Self::requires_response_issuer(metadata);
        self.client_authorization_on_other_origin = authorization_on_other_origin;
        self.oauth_client = Some(client_builder);
        Ok(())
    }
    /// validate authorization server metadata before starting authorization.
    fn validate_server_metadata(&self, response_type: &str) -> Result<(), AuthError> {
        let Some(metadata) = self.metadata.as_ref() else {
            return Ok(());
        };

        // RFC 8414 RECOMMENDS response_types_supported in the metadata. This field is optional,
        // but if present and does not include the flow we use ("code"), bail out early with a clear error.
        if let Some(response_types_supported) = metadata.response_types_supported.as_ref()
            && !response_types_supported.contains(&response_type.to_string())
        {
            return Err(AuthError::InvalidScope(response_type.to_string()));
        }

        // The client always sends an S256 challenge. A server that advertises
        // methods without S256 can't do the flow we require, so refuse it. A
        // server that omits the field is tolerated: it usually means the server
        // didn't advertise PKCE, not that it lacks S256.
        match &metadata.code_challenge_methods_supported {
            Some(methods) if !methods.iter().any(|m| m == "S256") => {
                return Err(AuthError::PkceUnsupported);
            }
            None => {
                warn!(
                    "authorization server metadata omits code_challenge_methods_supported; \
                     proceeding with an S256 challenge anyway"
                );
            }
            Some(_) => {}
        }

        Ok(())
    }
    /// Register a client through OAuth 2.0 Dynamic Client Registration (RFC 7591)
    /// and configure this manager with it.
    ///
    /// To read the server's whole response, or to keep this manager unconfigured,
    /// use [`Self::request_client_registration`].
    pub async fn register_client(
        &mut self,
        name: &str,
        redirect_uri: &str,
        scopes: &[&str],
    ) -> Result<OAuthClientConfig, AuthError> {
        let response = self
            .request_client_registration(name, redirect_uri, scopes)
            .await?;

        let config = OAuthClientConfig {
            client_id: response.client_id,
            // Some IdP returns a response where the field 'client_secret' is present but with empty string value.
            // In that case, the interpretation is that the client is a public client and does not have a secret during the
            // registration phase here, e.g. dynamic client registrations.
            //
            // Even though whether or not the empty string is valid is outside of the scope of Oauth2 spec,
            // we should treat it as no secret since otherwise we end up authenticating with a valid client_id with an empty client_secret
            // as a password, which is not a goal of the client secret.
            client_secret: response.client_secret.filter(|s| !s.is_empty()),
            redirect_uri: redirect_uri.to_string(),
            scopes: scopes.iter().map(|s| s.to_string()).collect(),
            application_type: self.application_type.clone(),
        };

        self.configure_client(config.clone())?;
        Ok(config)
    }

    /// Register a client through OAuth 2.0 Dynamic Client Registration (RFC 7591)
    /// and return the server's response, leaving this manager as it was.
    ///
    /// This sends the request [`Self::register_client`] sends, for a public
    /// client with one redirect URI, and needs metadata set through
    /// [`Self::set_metadata`]. It is for callers that store the registration and
    /// drive the rest of the flow themselves.
    ///
    /// The response is what the server sent, parsed and nothing more. The
    /// redirect URIs, the client name and the members in
    /// [`ClientRegistrationResponse::additional_fields`], such as
    /// `token_endpoint_auth_method`, are the server's and can differ from what
    /// was asked for, so check them before relying on them.
    /// [`ClientRegistrationResponse::client_secret`] is returned as sent, an
    /// empty string included. The type's `Debug` output hides it, along with
    /// the values in `additional_fields`.
    ///
    /// # Errors
    ///
    /// - [`AuthError::NoAuthorizationSupport`] when no metadata is set.
    /// - [`AuthError::RegistrationFailed`] when the metadata has no
    ///   `registration_endpoint`, the request fails, the server answers with an
    ///   error status, or the body is not a registration response with a
    ///   non-empty `client_id`.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use rmcp::transport::auth::AuthorizationManager;
    ///
    /// # async fn register() -> Result<(), Box<dyn std::error::Error>> {
    /// let mut manager = AuthorizationManager::new("https://mcp.example.com").await?;
    /// let resolution = manager.resolve_metadata().await?;
    /// manager.set_metadata(resolution.metadata);
    ///
    /// let registration = manager
    ///     .request_client_registration("My MCP Client", "http://localhost:8080/callback", &[])
    ///     .await?;
    ///
    /// println!("registered {} for {:?}", registration.client_id, registration.redirect_uris);
    /// # Ok(())
    /// # }
    /// ```
    pub async fn request_client_registration(
        &self,
        name: &str,
        redirect_uri: &str,
        scopes: &[&str],
    ) -> Result<ClientRegistrationResponse, AuthError> {
        let Some(metadata) = self.metadata.as_ref() else {
            return Err(AuthError::NoAuthorizationSupport);
        };
        self.check_expected_issuer(metadata)?;
        let Some(registration_url) = metadata.registration_endpoint.as_ref() else {
            return Err(AuthError::RegistrationFailed(
                "Dynamic client registration not supported".to_string(),
            ));
        };
        self.validate_server_metadata("code")?;

        let registration_request = ClientRegistrationRequest {
            client_name: name.to_string(),
            redirect_uris: vec![redirect_uri.to_string()],
            grant_types: vec![
                "authorization_code".to_string(),
                "refresh_token".to_string(),
            ],
            token_endpoint_auth_method: "none".to_string(), // public client
            response_types: vec!["code".to_string()],
            scope: if scopes.is_empty() {
                None
            } else {
                Some(scopes.join(" "))
            },
            application_type: self.application_type.clone(),
        };

        let request = oauth2::http::Request::builder()
            .method("POST")
            .uri(registration_url)
            .header(CONTENT_TYPE, "application/json")
            .body(
                serde_json::to_vec(&registration_request)
                    .map_err(|error| AuthError::RegistrationFailed(error.to_string()))?,
            )
            .map_err(|error| AuthError::RegistrationFailed(error.to_string()))?;
        let response = self
            .http_client
            .execute(OAuthHttpRequest::new(
                request,
                OAuthHttpRedirectPolicy::Follow,
            ))
            .await
            .map_err(|e| AuthError::RegistrationFailed(format!("HTTP request error: {}", e)))?;

        if !response.status().is_success() {
            let status = response.status();
            let error_text = String::from_utf8_lossy(response.body());

            return Err(AuthError::RegistrationFailed(format!(
                "HTTP {}: {}",
                status, error_text
            )));
        }

        debug!("registration response status: {:?}", response.status());
        let registration = serde_json::from_slice::<ClientRegistrationResponse>(response.body())
            .map_err(|e| AuthError::RegistrationFailed(format!("analyze response error: {}", e)))?;

        // A 2xx alone does not mean the registration is usable: without a
        // client identifier there is nothing to authorize or refresh with.
        if registration.client_id.is_empty() {
            return Err(AuthError::RegistrationFailed(
                "registration response did not include a client_id".to_string(),
            ));
        }

        Ok(registration)
    }

    /// use provided client id to configure oauth2 client instead of dynamic registration
    /// this is useful when you have a stored client id from previous registration
    pub fn configure_client_id(&mut self, client_id: &str) -> Result<(), AuthError> {
        let config = OAuthClientConfig {
            client_id: client_id.to_string(),
            client_secret: None,
            scopes: vec![],
            redirect_uri: self.base_url.to_string(),
            // keep the manager's current application_type
            application_type: None,
        };
        self.configure_client(config)
    }

    /// Whether `metadata` advertises RFC 9207 support, so the authorization
    /// callback must carry `iss`.
    fn requires_response_issuer(metadata: &AuthorizationMetadata) -> bool {
        metadata
            .additional_fields
            .get("authorization_response_iss_parameter_supported")
            .and_then(|value| value.as_bool())
            .unwrap_or(false)
    }

    /// Whether the authorization callback for the configured client must carry
    /// `iss`: its metadata advertises
    /// `authorization_response_iss_parameter_supported`, or its authorization
    /// endpoint is on another origin than its issuer and
    /// `allow_missing_response_issuer` is not set. The flag is read here, not
    /// when the client is configured, so it applies whether it is set before
    /// or after the client is configured.
    fn client_requires_issuer(&self) -> bool {
        self.client_advertises_response_issuer
            || (self.client_authorization_on_other_origin && !self.allow_missing_response_issuer)
    }

    /// generate authorization url
    pub async fn get_authorization_url(&self, scopes: &[&str]) -> Result<String, AuthError> {
        self.get_authorization_url_with_redirect(scopes, None).await
    }

    async fn get_authorization_url_with_redirect(
        &self,
        scopes: &[&str],
        redirect_uri: Option<&str>,
    ) -> Result<String, AuthError> {
        let oauth_client = self
            .oauth_client
            .as_ref()
            .ok_or_else(|| AuthError::InternalError("OAuth client not configured".to_string()))?;
        self.validate_server_metadata("code")?;

        let redirect_override = redirect_uri
            .map(|uri| {
                RedirectUrl::new(uri.to_string())
                    .map_err(|e| AuthError::OAuthError(format!("Invalid redirect URL: {e}")))
            })
            .transpose()?;

        // generate pkce challenge
        let (pkce_challenge, pkce_verifier) = PkceCodeChallenge::new_random_sha256();

        // build authorization request
        let mut auth_request = oauth_client
            .authorize_url(CsrfToken::new_random)
            .set_pkce_challenge(pkce_challenge)
            .add_extra_param("resource", self.oauth_resource().await);
        if let Some(redirect) = &redirect_override {
            auth_request = auth_request.set_redirect_uri(std::borrow::Cow::Owned(redirect.clone()));
        }

        // add request scopes
        for scope in scopes {
            auth_request = auth_request.add_scope(Scope::new(scope.to_string()));
        }

        let (auth_url, csrf_token) = auth_request.url();

        // store pkce verifier, expected issuer, the requested scopes, and the token endpoint
        // paired with this authorization URL for later use via state store. The issuer and
        // token endpoint are those of the client that built the URL, and so is whether the
        // callback must carry `iss`.
        let expected_issuer = self.client_issuer.clone();
        let require_issuer = self.client_requires_issuer();
        let effective_redirect = redirect_override
            .as_ref()
            .or_else(|| oauth_client.redirect_uri());
        let mut stored_state = StoredAuthorizationState::new_with_expected_issuer(
            &pkce_verifier,
            &csrf_token,
            expected_issuer,
            require_issuer,
        )
        .with_requested_scopes(scopes.iter().map(|s| s.to_string()).collect())
        .with_token_endpoint(Some(oauth_client.token_uri().to_string()));
        if let Some(redirect) = effective_redirect {
            stored_state = stored_state.with_redirect_uri(redirect.as_str());
        }
        self.state_store
            .save(csrf_token.secret(), stored_state)
            .await?;

        Ok(auth_url.to_string())
    }

    async fn oauth_resource(&self) -> String {
        self.discovered_resource
            .read()
            .await
            .clone()
            .unwrap_or_else(|| self.base_url.to_string())
    }

    /// get the current granted scopes
    pub async fn get_current_scopes(&self) -> Vec<String> {
        self.current_scopes.read().await.clone()
    }

    /// compute the union of current scopes and required scopes
    fn compute_scope_union(current: &[String], required: &str) -> Vec<String> {
        let mut scopes = current.to_vec();
        scopes.extend(required.split_whitespace().map(|s| s.to_string()));
        Self::dedup_scopes(scopes)
    }

    /// Scopes to put on a refresh request.
    ///
    /// `None` or an empty list omits the parameter. Otherwise only scopes from
    /// the original grant are kept. When that grant was not recorded, the
    /// caller-provided scopes are used as-is. Errors when the caller set scopes
    /// but none of them are in the original grant: omitting `scope` then would
    /// silently return the full grant instead of the narrower one asked for.
    fn refresh_request_scopes(
        explicit: Option<&[String]>,
        granted: &[String],
    ) -> Result<Vec<String>, AuthError> {
        let Some(explicit) = explicit.filter(|scopes| !scopes.is_empty()) else {
            return Ok(Vec::new());
        };
        if granted.is_empty() {
            return Ok(Self::dedup_scopes(explicit.to_vec()));
        }
        let granted_set: HashSet<&str> = granted.iter().map(String::as_str).collect();
        let kept = Self::dedup_scopes(
            explicit
                .iter()
                .filter(|scope| granted_set.contains(scope.as_str()))
                .cloned()
                .collect(),
        );
        if kept.is_empty() {
            return Err(AuthError::TokenRefreshFailed(format!(
                "none of the refresh scopes {explicit:?} are in the original grant {granted:?}"
            )));
        }
        Ok(kept)
    }

    /// deduplicate scopes preserving first-seen order (SEP-2350: stable for testability)
    fn dedup_scopes(scopes: Vec<String>) -> Vec<String> {
        let mut seen = std::collections::HashSet::new();
        scopes
            .into_iter()
            .filter(|s| seen.insert(s.clone()))
            .collect()
    }

    /// resolve the granted scope set from a token response (SEP-2350, RFC 6749 §5.1): an explicit
    /// `scope` may narrow the grant; an omitted one means the request was granted in full, so fall
    /// back to the requested scopes (or the previously granted set when none were recorded).
    fn resolve_granted_scopes(
        response_scopes: Option<Vec<String>>,
        requested_scopes: &[String],
        current_scopes: &[String],
    ) -> Vec<String> {
        match response_scopes {
            Some(scopes) => scopes,
            None if !requested_scopes.is_empty() => requested_scopes.to_vec(),
            None => current_scopes.to_vec(),
        }
    }

    /// check if a scope upgrade is possible and allowed
    pub async fn can_attempt_scope_upgrade(&self) -> bool {
        if !self.scope_upgrade_config.auto_upgrade {
            return false;
        }
        let attempts = *self.scope_upgrade_attempts.read().await;
        attempts < self.scope_upgrade_config.max_upgrade_attempts
    }

    /// Select scopes for initial authorization after resolving and setting metadata.
    ///
    /// Prefer the initial resource challenge, then protected resource metadata. If
    /// neither supplies scopes, use the caller-provided `default_scopes`. Pass an
    /// empty slice to omit scopes when discovery supplies none. Authorization-server
    /// scopes are not used as a fallback. When the selected scopes are nonempty,
    /// append `offline_access` if advertised by the authorization server, as with
    /// [`Self::select_scopes`].
    ///
    /// Unlike [`Self::select_scopes`], this does not accumulate previously requested
    /// scopes or challenges from metadata endpoints. Callers that need to override
    /// discovered scopes should pass those scopes directly to authorization instead.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rmcp::transport::AuthorizationManager;
    /// # async fn initial_scopes() -> Result<(), Box<dyn std::error::Error>> {
    /// let mut manager = AuthorizationManager::new("https://mcp.example.com/mcp").await?;
    /// let resolution = manager.resolve_metadata().await?;
    /// manager.set_metadata(resolution.metadata);
    /// let scopes = manager.select_initial_scopes(&[]).await;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn select_initial_scopes(&self, default_scopes: &[&str]) -> Vec<String> {
        let mut scopes = {
            let initial_scopes = self.initial_scopes.read().await;
            initial_scopes
                .challenge_scopes
                .as_ref()
                .filter(|scopes| !scopes.is_empty())
                .unwrap_or(&initial_scopes.resource_scopes)
                .clone()
        };
        if scopes.is_empty() {
            scopes = default_scopes
                .iter()
                .map(|scope| scope.to_string())
                .collect();
        }
        let mut scopes = Self::dedup_scopes(scopes);
        self.add_offline_access_if_supported(&mut scopes);
        scopes
    }

    /// Select cumulative scopes to request from the authorization server.
    ///
    /// For initial-login precedence instead of accumulation, use [`Self::select_initial_scopes`].
    pub fn select_scopes(
        &self,
        www_authenticate_scope: Option<&str>,
        default_scopes: &[&str],
    ) -> Vec<String> {
        let mut scopes = self.select_base_scopes(www_authenticate_scope, default_scopes);
        self.add_offline_access_if_supported(&mut scopes);
        scopes
    }

    /// select scopes following SEP-2350: re-authorization requests the union of the
    /// previously requested scopes and the newly challenged scopes. Server-reported
    /// scopes (WWW-Authenticate challenge, protected resource metadata) are operational
    /// requirements for the current operation, never an exclusive directive, so they
    /// accumulate rather than replace. The AS metadata and caller defaults only seed the
    /// request when nothing has been requested or challenged yet.
    fn select_base_scopes(
        &self,
        www_authenticate_scope: Option<&str>,
        default_scopes: &[&str],
    ) -> Vec<String> {
        let mut accumulated: Vec<String> = Vec::new();

        // previously requested scopes
        if let Ok(guard) = self.current_scopes.try_read() {
            accumulated.extend(guard.iter().cloned());
        }

        // newly challenged scopes for the current operation (RFC 6750 §3.1)
        if let Some(scope) = www_authenticate_scope {
            accumulated.extend(scope.split_whitespace().map(|s| s.to_string()));
        }
        if let Ok(guard) = self.www_auth_scopes.try_read() {
            accumulated.extend(guard.iter().cloned());
        }

        // scopes required for the current operation per protected resource metadata (RFC 9728)
        if let Ok(guard) = self.resource_scopes.try_read() {
            accumulated.extend(guard.iter().cloned());
        }

        if !accumulated.is_empty() {
            return Self::dedup_scopes(accumulated);
        }

        if let Some(metadata) = &self.metadata
            && let Some(scopes_supported) = &metadata.scopes_supported
            && !scopes_supported.is_empty()
        {
            return scopes_supported.clone();
        }

        default_scopes.iter().map(|s| s.to_string()).collect()
    }

    /// SEP-2207: when the AS advertises `offline_access` in `scopes_supported`, append
    /// it so OIDC-flavored Authorization Servers will issue refresh tokens.
    fn add_offline_access_if_supported(&self, scopes: &mut Vec<String>) {
        if scopes.is_empty() || scopes.iter().any(|s| s == "offline_access") {
            return;
        }
        if let Some(metadata) = &self.metadata
            && let Some(supported) = &metadata.scopes_supported
            && supported.iter().any(|s| s == "offline_access")
        {
            scopes.push("offline_access".to_string());
        }
    }

    /// attempt to upgrade scopes after receiving a 403 insufficient_scope error.
    /// returns the authorization URL for re-authorization with upgraded scopes.
    pub async fn request_scope_upgrade(&self, required_scope: &str) -> Result<String, AuthError> {
        self.request_scope_upgrade_with_redirect(required_scope, None)
            .await
    }

    async fn request_scope_upgrade_with_redirect(
        &self,
        required_scope: &str,
        redirect_uri: Option<&str>,
    ) -> Result<String, AuthError> {
        if !self.scope_upgrade_config.auto_upgrade {
            return Err(AuthError::InvalidScope(
                "Scope upgrade is disabled".to_string(),
            ));
        }
        if let Some(uri) = redirect_uri {
            RedirectUrl::new(uri.to_string())
                .map_err(|e| AuthError::OAuthError(format!("Invalid redirect URL: {e}")))?;
        }

        let mut attempts = self.scope_upgrade_attempts.write().await;
        if *attempts >= self.scope_upgrade_config.max_upgrade_attempts {
            return Err(AuthError::InvalidScope(format!(
                "Maximum scope upgrade attempts ({}) exceeded",
                self.scope_upgrade_config.max_upgrade_attempts
            )));
        }

        *attempts += 1;
        drop(attempts);

        let current_scopes = self.current_scopes.read().await.clone();
        let mut upgraded_scopes = Self::compute_scope_union(&current_scopes, required_scope);
        self.add_offline_access_if_supported(&mut upgraded_scopes);

        debug!(
            "Requesting scope upgrade: current={:?}, required={}, union={:?}",
            current_scopes, required_scope, upgraded_scopes
        );

        let scope_refs: Vec<&str> = upgraded_scopes.iter().map(|s| s.as_str()).collect();
        self.get_authorization_url_with_redirect(&scope_refs, redirect_uri)
            .await
    }

    /// reset scope upgrade attempt counter
    pub async fn reset_scope_upgrade_attempts(&self) {
        *self.scope_upgrade_attempts.write().await = 0;
    }

    /// get the number of scope upgrade attempts made
    pub async fn get_scope_upgrade_attempts(&self) -> u32 {
        *self.scope_upgrade_attempts.read().await
    }

    /// Whether the authorization endpoint is on the same origin as the issuer, or,
    /// when the metadata names no issuer, as the token endpoint.
    fn authorization_endpoint_shares_origin(
        authorization_endpoint: &Url,
        issuer: Option<&str>,
        token_endpoint: &Url,
    ) -> bool {
        let bound_to = match issuer {
            Some(issuer) => Url::parse(issuer).ok(),
            None => Some(token_endpoint.clone()),
        };
        bound_to.is_some_and(|bound_to| Self::is_same_origin(&bound_to, authorization_endpoint))
    }

    fn validate_authorization_response_issuer(
        stored_state: &StoredAuthorizationState,
        received_issuer: Option<&str>,
    ) -> Result<(), AuthError> {
        let Some(expected_issuer) = stored_state.expected_issuer.as_deref() else {
            if received_issuer.is_some() || stored_state.require_issuer {
                return Err(AuthError::AuthorizationFailed(
                    "Authorization callback issuer cannot be validated because expected issuer was not recorded"
                        .to_string(),
                ));
            }
            // Without issuer metadata from discovery and without an issuer-bearing
            // callback, there is no stable value to bind to. This preserves
            // compatibility with older authorization servers.
            return Ok(());
        };
        let Some(received_issuer) = received_issuer else {
            if stored_state.require_issuer {
                return Err(AuthError::AuthorizationServerMissingIssuer {
                    expected_issuer: expected_issuer.to_string(),
                });
            }
            // SEP-2468 recommends RFC 9207 `iss`, but tolerate older authorization
            // servers that do not advertise support for backwards compatibility.
            return Ok(());
        };
        if received_issuer != expected_issuer {
            return Err(AuthError::AuthorizationServerMismatch {
                expected_issuer: expected_issuer.to_string(),
                received_issuer: received_issuer.to_string(),
            });
        }
        Ok(())
    }

    /// Check that `client` is configured for the authorization server recorded
    /// in `stored_state`: the same token endpoint and the same issuer. The
    /// authorization code belongs to the server the authorization URL was
    /// created for, and the tokens are saved under this client's issuer, so a
    /// state recorded for another token endpoint or issuer, or with no
    /// recorded token endpoint, is refused.
    fn validate_authorization_state_server(
        &self,
        stored_state: &StoredAuthorizationState,
        client: &OAuthClient,
    ) -> Result<(), AuthError> {
        let configured = client.token_uri().as_str();
        let recorded = stored_state.token_endpoint.as_deref();
        if recorded == Some(configured) && stored_state.expected_issuer == self.client_issuer {
            return Ok(());
        }
        // Token endpoints are reported without their userinfo, query and
        // fragment, which can hold values that don't belong in an error or a
        // log.
        let configured = url_for_display(configured);
        let configured = configured.as_str();
        let recorded = recorded.map(url_for_display);
        let recorded = recorded.as_deref();
        tracing::warn!(
            recorded_token_endpoint = ?recorded,
            configured_token_endpoint = configured,
            recorded_issuer = ?stored_state.expected_issuer,
            configured_issuer = ?self.client_issuer,
            "authorization state belongs to a different authorization server; authorization not completed"
        );
        let Some(recorded) = recorded else {
            return Err(AuthError::AuthorizationFailed(
                "Authorization state does not record the token endpoint it was started for; keep `StoredAuthorizationState::token_endpoint` in the `StateStore`, or start a new authorization"
                    .to_string(),
            ));
        };
        let describe = |token_endpoint: &str, issuer: Option<&str>| match issuer {
            Some(issuer) => format!("token endpoint {token_endpoint} with issuer {issuer}"),
            None => format!("token endpoint {token_endpoint} with no issuer"),
        };
        let hidden_difference =
            if recorded == configured && stored_state.expected_issuer == self.client_issuer {
                "; the token endpoints differ in a part that is not shown"
            } else {
                ""
            };
        Err(AuthError::AuthorizationFailed(format!(
            "Authorization was started for {}, but this client is configured for {}{hidden_difference}",
            describe(recorded, stored_state.expected_issuer.as_deref()),
            describe(configured, self.client_issuer.as_deref()),
        )))
    }

    /// exchange authorization code for access token, for a callback without
    /// `iss`
    ///
    /// This fails with [`AuthError::AuthorizationServerMissingIssuer`] when the
    /// authorization server requires `iss`; pass it to
    /// [`Self::exchange_code_for_token_with_issuer`] instead. See there for
    /// when the exchange is refused.
    pub async fn exchange_code_for_token(
        &self,
        code: &str,
        csrf_token: &str,
    ) -> Result<OAuthTokenResponse, AuthError> {
        self.exchange_code_for_token_with_issuer(code, csrf_token, None)
            .await
    }

    /// exchange authorization code for access token, checking the RFC 9207
    /// authorization response issuer (`iss`) of the callback
    ///
    /// Pass the callback's `iss` as `received_issuer`, or `None` when it has
    /// none. [`AuthorizationSession::handle_callback_url`] reads it from the
    /// redirect URL.
    ///
    /// A callback without `iss` is refused with
    /// [`AuthError::AuthorizationServerMissingIssuer`] when the authorization
    /// server metadata advertises
    /// `authorization_response_iss_parameter_supported`, or when its
    /// authorization endpoint is on another origin than its issuer and
    /// [`Self::set_allow_missing_response_issuer`] does not allow that. When
    /// the metadata names no issuer, the token endpoint's origin stands in for
    /// the issuer's, and a callback that needs `iss` or carries one is refused
    /// with [`AuthError::AuthorizationFailed`]. Otherwise a callback whose
    /// `iss` is not the issuer is refused with
    /// [`AuthError::AuthorizationServerMismatch`].
    ///
    /// The authorization state must record this client's token endpoint and
    /// issuer, as [`Self::get_authorization_url`] does. Otherwise this returns
    /// [`AuthError::AuthorizationFailed`].
    ///
    /// A refused callback sends nothing and leaves the authorization state in
    /// the [`StateStore`], so a forged callback does not discard it, and a
    /// manager configured for the recorded authorization server can still
    /// complete the authorization.
    pub async fn exchange_code_for_token_with_issuer(
        &self,
        code: &str,
        csrf_token: &str,
        received_issuer: Option<&str>,
    ) -> Result<OAuthTokenResponse, AuthError> {
        self.exchange_code_for_token_inner(code, csrf_token, received_issuer, None)
            .await
    }

    async fn exchange_code_for_token_inner(
        &self,
        code: &str,
        csrf_token: &str,
        received_issuer: Option<&str>,
        session_redirect_uri: Option<&str>,
    ) -> Result<OAuthTokenResponse, AuthError> {
        debug!("start exchange code for token: {:?}", code);
        let oauth_client = self
            .oauth_client
            .as_ref()
            .ok_or_else(|| AuthError::InternalError("OAuth client not configured".to_string()))?;

        // Load state from state store using CSRF token as key
        let mut stored_state =
            self.state_store.load(csrf_token).await?.ok_or_else(|| {
                AuthError::InternalError("Authorization state not found".to_string())
            })?;

        Self::validate_authorization_response_issuer(&stored_state, received_issuer)?;
        self.validate_authorization_state_server(&stored_state, oauth_client)?;
        // The state belongs to this client, so it is held to this client's
        // requirement even when an earlier version saved it without one.
        stored_state.require_issuer |= self.client_requires_issuer();
        Self::validate_authorization_response_issuer(&stored_state, received_issuer)?;

        let redirect_override = stored_state
            .redirect_uri
            .as_deref()
            .or_else(|| session_redirect_uri.filter(|uri| !uri.is_empty()))
            .map(|uri| {
                RedirectUrl::new(uri.to_string())
                    .map_err(|e| AuthError::OAuthError(format!("Invalid redirect URL: {e}")))
            })
            .transpose()?;

        // Consume state only after the callback is bound to the expected issuer
        // and this client is confirmed to be configured for the authorization
        // server the authorization was started for. A callback with the correct
        // state but a forged or missing required `iss`, or one handled by a
        // client configured for another authorization server, must not discard
        // the PKCE verifier needed to complete the authorization.
        self.state_store.delete(csrf_token).await?;

        // capture requested scopes before the state is consumed
        let requested_scopes = stored_state.requested_scopes.clone();

        // Reconstruct the PKCE verifier
        let pkce_verifier = stored_state.into_pkce_verifier();

        debug!("client_id: {:?}", oauth_client.client_id());

        // exchange token
        let mut token_request = oauth_client
            .exchange_code(AuthorizationCode::new(code.to_string()))
            .set_pkce_verifier(pkce_verifier)
            .add_extra_param("resource", self.oauth_resource().await);
        if let Some(redirect) = &redirect_override {
            token_request =
                token_request.set_redirect_uri(std::borrow::Cow::Owned(redirect.clone()));
        }
        let token_result = match token_request
            .request_async(&OAuth2HttpClient {
                client: self.http_client.as_ref(),
                redirect_policy: OAuthHttpRedirectPolicy::Stop,
            })
            .await
        {
            Ok(token) => token,
            Err(RequestTokenError::Parse(_, body)) => {
                match serde_json::from_slice::<OAuthTokenResponse>(&body) {
                    Ok(parsed) => {
                        warn!(
                            "token exchange failed to parse completely but included a valid token response. Accepting it."
                        );
                        parsed
                    }
                    Err(parse_err) => {
                        return Err(AuthError::TokenExchangeFailed(parse_err.to_string()));
                    }
                }
            }
            Err(e) => {
                return Err(AuthError::TokenExchangeFailed(e.to_string()));
            }
        };

        debug!("exchange token result: {:?}", token_result);

        // SEP-2350: an omitted `scope` means the grant equals the request (RFC 6749 §5.1).
        let response_scopes = token_result
            .scopes()
            .map(|scopes| scopes.iter().map(|s| s.to_string()).collect());
        let granted_scopes = {
            let current = self.current_scopes.read().await;
            Self::resolve_granted_scopes(response_scopes, &requested_scopes, &current)
        };

        *self.current_scopes.write().await = granted_scopes.clone();
        *self.scope_upgrade_attempts.write().await = 0;

        let client_id = oauth_client.client_id().to_string();
        let stored = StoredCredentials {
            client_id,
            token_response: Some(token_result.clone()),
            granted_scopes,
            token_received_at: Some(Self::now_epoch_secs()),
            issuer: self.client_server(oauth_client),
        };
        self.credential_store.save(stored).await?;

        Ok(token_result)
    }

    fn now_epoch_secs() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
    }

    fn metadata_issuer(&self) -> Option<String> {
        self.metadata.as_ref().and_then(|m| m.issuer.clone())
    }

    /// The authorization server the current metadata describes, as recorded
    /// in [`StoredCredentials::issuer`]: its `issuer`, or its token endpoint
    /// when it has none.
    fn metadata_server(&self) -> Option<String> {
        self.metadata.as_ref().map(|metadata| {
            metadata
                .issuer
                .clone()
                .unwrap_or_else(|| metadata.token_endpoint.clone())
        })
    }

    /// The authorization server `client` was configured for, as recorded in
    /// [`StoredCredentials::issuer`]. Tokens requested through `client` come
    /// from this server even if the metadata has changed since.
    fn client_server(&self, client: &OAuthClient) -> Option<String> {
        Some(
            self.client_issuer
                .clone()
                .unwrap_or_else(|| client.token_uri().to_string()),
        )
    }

    /// Upper bound on the proactive refresh buffer. A token is refreshed once less
    /// than `min(REFRESH_BUFFER_SECS, expires_in / 2)` seconds remain, so a
    /// short-lived token is not refreshed on every call, and an expired token is
    /// always refreshed.
    const REFRESH_BUFFER_SECS: u64 = 30;

    /// Get access token from local credential store.
    /// If expired, refresh it automatically when a refresh token is available.
    /// When the access token has expired and no refresh token is available, or the
    /// authorization server rejects the refresh token, returns
    /// [`AuthError::AuthorizationRequired`] so the caller can re-authenticate.
    /// Transient refresh failures return [`AuthError::TokenRefreshFailed`] so the
    /// caller can retry; other errors are propagated as-is.
    pub async fn get_access_token(&self) -> Result<String, AuthError> {
        self.get_access_token_with_clock(Self::now_epoch_secs).await
    }

    #[cfg(test)]
    async fn get_access_token_at(&self, now_epoch_secs: u64) -> Result<String, AuthError> {
        self.get_access_token_with_clock(|| now_epoch_secs).await
    }

    async fn get_access_token_with_clock(
        &self,
        now_epoch_secs: impl FnOnce() -> u64 + Send,
    ) -> Result<String, AuthError> {
        let stored = self.credential_store.load().await?;
        let Some(stored_creds) = stored else {
            return Err(AuthError::AuthorizationRequired);
        };
        let Some(creds) = stored_creds.token_response.as_ref() else {
            return Err(AuthError::AuthorizationRequired);
        };

        if let (Some(expires_in), Some(received_at)) =
            (creds.expires_in(), stored_creds.token_received_at)
        {
            // Loading credentials can take long enough to cross the refresh boundary.
            let elapsed = now_epoch_secs().saturating_sub(received_at);
            let remaining = expires_in.as_secs().saturating_sub(elapsed);

            let buffer = Self::REFRESH_BUFFER_SECS.min(expires_in.as_secs() / 2);
            if remaining < buffer.max(1) {
                tracing::info!(
                    remaining_secs = remaining,
                    "Access token expired or nearly expired, refreshing."
                );
                return self.try_refresh_or_reauth().await;
            }
        }

        // When expiry info is unavailable (e.g., credentials stored before
        // token_received_at was tracked), skip the expiry check and return
        // the token as-is.
        Ok(creds.access_token().secret().to_string())
    }

    /// Attempt to refresh the token. If refresh fails because there is no
    /// refresh token or the server rejected it, return `AuthorizationRequired`
    /// so the caller can re-prompt the user. Infrastructure errors (e.g. store
    /// I/O failures, misconfigured client) are propagated as-is.
    pub(crate) async fn try_refresh_or_reauth(&self) -> Result<String, AuthError> {
        match self.refresh_token().await {
            Ok(new_creds) => {
                tracing::info!("Refreshed access token.");
                Ok(new_creds.access_token().secret().to_string())
            }
            Err(e @ (AuthError::AuthorizationRequired | AuthError::TokenRefreshRejected(_))) => {
                tracing::warn!(error = %e, "Token refresh not possible, re-authorization required.");
                Err(AuthError::AuthorizationRequired)
            }
            Err(e) => Err(e),
        }
    }

    /// refresh access token
    pub async fn refresh_token(&self) -> Result<OAuthTokenResponse, AuthError> {
        let oauth_client = self
            .oauth_client
            .as_ref()
            .ok_or_else(|| AuthError::InternalError("OAuth client not configured".to_string()))?;

        // Held for the rest of this function so the load, the exchange, and the
        // save stay inside one guarded section.
        let _refresh_guard = self.credential_store.acquire_refresh_guard().await?;
        let stored = self.credential_store.load().await?;
        let stored_credentials = stored.ok_or(AuthError::AuthorizationRequired)?;
        // Refreshing with another client's stored token would put that token on a
        // request authenticated as this client.
        if stored_credentials.client_id != oauth_client.client_id().as_str() {
            tracing::warn!(
                stored_client_id = stored_credentials.client_id.as_str(),
                configured_client_id = oauth_client.client_id().as_str(),
                "stored credentials belong to a different client; reauthorization required"
            );
            return Err(AuthError::AuthorizationRequired);
        }
        // A refresh goes to the server this client was configured for, so
        // credentials not recorded for that server, including credentials with
        // no recorded server, need a new authorization.
        if stored_credentials.recorded_for(
            self.client_issuer.as_deref(),
            oauth_client.token_uri().as_str(),
        ) != Some(true)
        {
            tracing::warn!(
                stored_issuer = ?stored_credentials.issuer,
                configured_issuer = ?self.client_issuer,
                "stored credentials belong to a different authorization server; reauthorization required"
            );
            return Err(AuthError::AuthorizationRequired);
        }
        let current_credentials = stored_credentials
            .token_response
            .as_ref()
            .ok_or(AuthError::AuthorizationRequired)?;

        let refresh_token = current_credentials
            .refresh_token()
            .ok_or(AuthError::AuthorizationRequired)?;
        debug!("refresh token present, attempting refresh");

        let refresh_token_value = RefreshToken::new(refresh_token.secret().to_string());
        let mut refresh_request = oauth_client
            .exchange_refresh_token(&refresh_token_value)
            // RFC 8707: the resource indicator is required on token requests, including refreshes
            .add_extra_param("resource", self.oauth_resource().await);
        // RFC 6749 §6: `scope` is optional on refresh and must not exceed the
        // original grant. Omit it unless the caller set scopes explicitly.
        let granted_scopes = stored_credentials.granted_scopes.clone();
        let original_grant = granted_scopes.clone();
        let scopes_to_send =
            Self::refresh_request_scopes(self.refresh_scopes.as_deref(), &granted_scopes)?;
        for scope in scopes_to_send.iter().cloned() {
            refresh_request = refresh_request.add_scope(Scope::new(scope));
        }
        // Omitting `scope` asks for the original grant. Keep that as the
        // fallback when the token response also omits `scope` (RFC 6749 §5.1).
        let asked_for_subset = !scopes_to_send.is_empty();
        let requested_scopes = if scopes_to_send.is_empty() {
            granted_scopes
        } else {
            scopes_to_send
        };
        let mut token_result = match refresh_request
            .request_async(&OAuth2HttpClient {
                client: self.http_client.as_ref(),
                redirect_policy: self.refresh_redirect_policy,
            })
            .await
        {
            Ok(token_result) => token_result,
            Err(error) => match &error {
                RequestTokenError::ServerResponse(response)
                    if response.error() == &BasicErrorResponseType::InvalidGrant =>
                {
                    if let Err(store_error) = self
                        .credential_store
                        .on_refresh_token_rejected(&stored_credentials)
                        .await
                    {
                        tracing::warn!(
                            error = %store_error,
                            "Failed to handle rejected refresh token"
                        );
                    }
                    return Err(AuthError::TokenRefreshRejected(error.to_string()));
                }
                _ => return Err(AuthError::TokenRefreshFailed(error.to_string())),
            },
        };

        // RFC 6749 section 6: issuing a new refresh token on refresh is optional.
        // When the response omits one, keep the existing refresh token rather than
        // dropping it. When a new one is present, the response value is used as-is.
        if token_result.refresh_token().is_none() {
            token_result.set_refresh_token(Some(refresh_token_value));
        }

        let response_scopes = token_result
            .scopes()
            .map(|scopes| scopes.iter().map(|s| s.to_string()).collect());
        let granted_scopes = {
            let current = self.current_scopes.read().await;
            Self::resolve_granted_scopes(response_scopes, &requested_scopes, &current)
        };

        *self.current_scopes.write().await = granted_scopes.clone();

        // RFC 6749 §6: a refresh never changes the refresh token's scope, even
        // when the access token comes back narrower. Keep the original grant so
        // later refreshes can still ask for any of it. An unknown grant (imported
        // or legacy credentials) stays unknown after a refresh that asked for a
        // subset, since that response only shows the subset.
        let stored_grant = if original_grant.is_empty() && !asked_for_subset {
            granted_scopes
        } else {
            original_grant
        };

        let client_id = oauth_client.client_id().to_string();
        let stored = StoredCredentials {
            client_id,
            token_response: Some(token_result.clone()),
            granted_scopes: stored_grant,
            token_received_at: Some(Self::now_epoch_secs()),
            issuer: self.client_server(oauth_client),
        };
        self.credential_store.save(stored).await?;

        Ok(token_result)
    }

    /// prepare request, add authorization header
    pub async fn prepare_request(
        &self,
        request: reqwest::RequestBuilder,
    ) -> Result<reqwest::RequestBuilder, AuthError> {
        let token = self.get_access_token().await?;
        Ok(request.header(AUTHORIZATION, format!("Bearer {}", token)))
    }

    /// handle response, check if need to re-authorize or scope upgrade
    pub async fn handle_response(
        &self,
        response: reqwest::Response,
    ) -> Result<reqwest::Response, AuthError> {
        if response.status() == StatusCode::UNAUTHORIZED {
            return Err(AuthError::AuthorizationRequired);
        }
        if response.status() == StatusCode::FORBIDDEN {
            for value in response.headers().get_all(WWW_AUTHENTICATE).iter() {
                let Ok(value_str) = value.to_str() else {
                    continue;
                };
                let params = Self::extract_www_authenticate_params(
                    value_str,
                    &self.base_url,
                    self.allow_private_metadata_addresses,
                );
                if params.is_insufficient_scope() {
                    let required_scope = params.scope.unwrap_or_default();
                    return Err(AuthError::InsufficientScope {
                        required_scope,
                        upgrade_url: None,
                    });
                }
            }
            return Err(AuthError::AuthorizationFailed("Forbidden".to_string()));
        }
        Ok(response)
    }

    /// Generate discovery endpoint URLs following the priority order in spec-2025-11-25 4.3 "Authorization Server Metadata Discovery".
    fn generate_discovery_urls(base_url: &Url) -> Vec<Url> {
        let mut candidates = Vec::new();
        let path = base_url.path();
        let trimmed = path.trim_start_matches('/').trim_end_matches('/');
        let mut push_candidate = |discovery_path: String| {
            let mut discovery_url = base_url.clone();
            discovery_url.set_query(None);
            discovery_url.set_fragment(None);
            discovery_url.set_path(&discovery_path);
            candidates.push(discovery_url);
        };
        if trimmed.is_empty() {
            // No path components: try OAuth first, then OpenID Connect
            push_candidate("/.well-known/oauth-authorization-server".to_string());
            push_candidate("/.well-known/openid-configuration".to_string());
        } else {
            // Path components present: prefer OAuth discovery before OpenID Connect fallbacks.
            // 1. OAuth 2.0 with path insertion
            push_candidate(format!("/.well-known/oauth-authorization-server/{trimmed}"));
            // 2. OpenID Connect with path insertion
            push_candidate(format!("/.well-known/openid-configuration/{trimmed}"));
            // 3. OpenID Connect with path appending
            push_candidate(format!("/{trimmed}/.well-known/openid-configuration"));
            // 4. Canonical OAuth fallback (without path suffix)
            push_candidate("/.well-known/oauth-authorization-server".to_string());
        }

        candidates
    }

    async fn try_discover_oauth_server(
        &self,
        base_url: &Url,
        expected_issuer: Option<&str>,
    ) -> Result<Option<AuthorizationMetadata>, AuthError> {
        for discovery_url in Self::generate_discovery_urls(base_url) {
            let Some(expected_issuer) = expected_issuer
                .map(str::to_owned)
                .or_else(|| Self::expected_issuer_for_authorization_metadata_url(&discovery_url))
            else {
                continue;
            };
            if let Some(metadata) = self
                .fetch_authorization_metadata(&discovery_url, &expected_issuer)
                .await?
            {
                return Ok(Some(metadata));
            }
        }
        Ok(None)
    }

    async fn fetch_authorization_metadata(
        &self,
        discovery_url: &Url,
        expected_issuer: &str,
    ) -> Result<Option<AuthorizationMetadata>, AuthError> {
        debug!("discovery url: {:?}", discovery_url);
        let response = self
            .discovery_get(discovery_url)
            .await
            .map_err(|error| Self::discovery_failed(discovery_url, error))?;

        if response.status() != StatusCode::OK {
            debug!("discovery returned non-200: {}", response.status());
            return Ok(None);
        }

        match serde_json::from_slice::<AuthorizationMetadata>(response.body()) {
            Ok(metadata) => {
                self.validate_authorization_metadata_issuer(expected_issuer, &metadata)?;
                Ok(Some(metadata))
            }
            Err(err) => {
                debug!("Failed to parse metadata for {}: {}", discovery_url, err);
                Ok(None) // malformed JSON ⇒ try next candidate
            }
        }
    }

    fn expected_issuer_for_authorization_metadata_url(discovery_url: &Url) -> Option<String> {
        let path = discovery_url.path();
        let oauth_prefix = "/.well-known/oauth-authorization-server";
        let oidc_prefix = "/.well-known/openid-configuration";

        let appended_path = path.strip_suffix('/').unwrap_or(path);

        let issuer_path = if path == oauth_prefix || path == oidc_prefix {
            ""
        } else if let Some(suffix) = path.strip_prefix(&format!("{oauth_prefix}/")) {
            // RFC 8414 path-insertion form
            suffix
        } else if let Some(suffix) = path.strip_prefix(&format!("{oidc_prefix}/")) {
            // MCP-required OpenID Connect path-insertion compatibility form
            suffix
        } else {
            // Path-appended form, as served by OpenID Connect providers, Okta and Keycloak
            let prefix = appended_path
                .strip_suffix(oidc_prefix)
                .or_else(|| appended_path.strip_suffix(oauth_prefix))?;
            prefix.trim_start_matches('/')
        };

        let mut issuer = discovery_url.clone();
        issuer.set_query(None);
        issuer.set_fragment(None);
        if issuer_path.is_empty() {
            issuer.set_path("");
        } else {
            issuer.set_path(&format!("/{issuer_path}"));
        }
        Some(issuer.to_string())
    }

    /// Rewrite a derived issuer with the scheme and authority of the metadata URL as it was
    /// advertised (e.g. an explicit default port), for the RFC 8414 string comparison.
    fn advertised_issuer_for_authorization_metadata_url(
        advertised: &str,
        derived_issuer: &str,
    ) -> Option<String> {
        fn authority_end(url: &str) -> Option<usize> {
            let start = url.find("://")? + 3;
            Some(
                url[start..]
                    .find(['/', '?', '#'])
                    .map_or(url.len(), |offset| start + offset),
            )
        }

        let advertised_origin = &advertised[..authority_end(advertised)?];
        let issuer_path = &derived_issuer[authority_end(derived_issuer)?..];
        Some(format!("{advertised_origin}{issuer_path}"))
    }

    fn issuer_identifiers_match(received_issuer: &str, expected_issuer: &str) -> bool {
        if received_issuer == expected_issuer {
            return true;
        }

        let trim_root_slash = |issuer: &str| -> String {
            issuer
                .strip_suffix('/')
                .filter(|without_slash| {
                    Url::parse(without_slash)
                        .map(|url| url.path().is_empty() || url.path() == "/")
                        .unwrap_or(false)
                })
                .unwrap_or(issuer)
                .to_string()
        };

        trim_root_slash(received_issuer) == trim_root_slash(expected_issuer)
    }

    fn validate_authorization_metadata_issuer(
        &self,
        expected_issuer: &str,
        metadata: &AuthorizationMetadata,
    ) -> Result<(), AuthError> {
        let Some(received_issuer) = metadata.issuer.as_deref() else {
            if self.allow_missing_issuer {
                return Ok(());
            }
            return Err(AuthError::AuthorizationServerMissingIssuer {
                expected_issuer: expected_issuer.to_string(),
            });
        };
        if !Self::issuer_identifiers_match(received_issuer, expected_issuer) {
            return Err(AuthError::AuthorizationServerMismatch {
                expected_issuer: expected_issuer.to_string(),
                received_issuer: received_issuer.to_string(),
            });
        }
        Ok(())
    }

    /// Check `metadata` against the issuer set through
    /// [`Self::set_expected_issuer`]. Metadata without an issuer cannot be
    /// compared, so it is refused whatever `allow_missing_issuer` says.
    fn check_expected_issuer(&self, metadata: &AuthorizationMetadata) -> Result<(), AuthError> {
        let Some(expected_issuer) = self.expected_issuer.as_deref() else {
            return Ok(());
        };
        let Some(received_issuer) = metadata.issuer.as_deref() else {
            return Err(AuthError::AuthorizationServerMissingIssuer {
                expected_issuer: expected_issuer.to_string(),
            });
        };
        if !Self::issuer_identifiers_match(received_issuer, expected_issuer) {
            return Err(AuthError::AuthorizationServerMismatch {
                expected_issuer: expected_issuer.to_string(),
                received_issuer: received_issuer.to_string(),
            });
        }
        Ok(())
    }

    async fn discover_oauth_server_via_resource_metadata(
        &self,
        probe: ResourceProbe,
    ) -> Result<Option<(DiscoveredProtectedResource, Option<AuthorizationMetadata>)>, AuthError>
    {
        let Some((resource_metadata_url, resource_metadata)) =
            self.discover_resource_metadata(probe).await?
        else {
            return Ok(None);
        };
        self.authorization_metadata_from_resource_metadata(
            &resource_metadata_url,
            resource_metadata,
        )
        .await
        .map(Some)
    }

    /// Read protected resource metadata from the url a `WWW-Authenticate`
    /// challenge advertised.
    async fn discover_oauth_server_from_resource_metadata_url(
        &self,
        resource_metadata_url: &Url,
    ) -> Result<Option<(DiscoveredProtectedResource, Option<AuthorizationMetadata>)>, AuthError>
    {
        let Some(resource_metadata) = self
            .fetch_resource_metadata_from_url(
                resource_metadata_url,
                ResourceMetadataUrlOrigin::Advertised,
            )
            .await?
        else {
            return Ok(None);
        };

        self.authorization_metadata_from_resource_metadata(resource_metadata_url, resource_metadata)
            .await
            .map(Some)
    }

    /// Walk the authorization servers a protected resource metadata document
    /// names, keeping the first one that answers with usable metadata. A document
    /// that names servers and none of them answers is an error, not a reason to
    /// go looking elsewhere; a document that names none returns no metadata.
    ///
    /// The document arrives here through `read_resource_metadata`, which is where
    /// it is decided to be this resource's metadata at all.
    async fn authorization_metadata_from_resource_metadata(
        &self,
        resource_metadata_url: &Url,
        resource_metadata: ResourceServerMetadata,
    ) -> Result<(DiscoveredProtectedResource, Option<AuthorizationMetadata>), AuthError> {
        let mut protected_resource = DiscoveredProtectedResource {
            resource: resource_metadata.resource.unwrap_or_default(),
            scopes_supported: resource_metadata.scopes_supported,
            authorization_server: None,
        };

        self.discovered_resource
            .write()
            .await
            .replace(protected_resource.resource.clone());

        self.initial_scopes.write().await.resource_scopes = protected_resource
            .scopes_supported
            .clone()
            .unwrap_or_default();
        // store scopes_supported from protected resource metadata for select_scopes()
        if let Some(scopes) = &protected_resource.scopes_supported
            && !scopes.is_empty()
        {
            *self.resource_scopes.write().await = scopes.clone();
        }

        // A server naming the same authorization server in both the singular draft
        // field and the list would otherwise have each of that server's well-known
        // forms requested twice.
        let mut candidates: Vec<String> = Vec::new();
        let mut push_candidate = |candidate: String| {
            let candidate = candidate.trim();
            if !candidate.is_empty() && !candidates.iter().any(|kept| kept == candidate) {
                candidates.push(candidate.to_string());
            }
        };

        if let Some(single) = resource_metadata.authorization_server {
            push_candidate(single);
        }
        for candidate in resource_metadata.authorization_servers.unwrap_or_default() {
            push_candidate(candidate);
        }

        if candidates.is_empty() {
            debug!(
                "protected resource metadata at {resource_metadata_url} names no authorization server"
            );
            return Ok((protected_resource, None));
        }

        for candidate in &candidates {
            // `Url` normalizes the identifier (e.g. drops an explicit default port), but
            // RFC 8414 compares issuers as strings, so keep the advertised form when it
            // is already absolute.
            let (candidate_url, advertised_issuer) = match Url::parse(candidate) {
                Ok(url) => (url, Some(candidate.as_str())),
                Err(_) => match resource_metadata_url.join(candidate) {
                    Ok(url) => (url, None),
                    Err(e) => {
                        debug!("Failed to resolve authorization server URL `{candidate}`: {e}");
                        continue;
                    }
                },
            };

            // A resource at a private address may name its own HTTPS origin as issuer.
            let allow_private = self.allow_private_metadata_addresses
                || (candidate_url.scheme() == "https"
                    && Self::is_same_origin(&self.base_url, &candidate_url));
            if !Self::is_allowed_metadata_url(&self.base_url, &candidate_url, allow_private) {
                warn!("rejecting authorization server metadata URL `{candidate_url}`");
                continue;
            }

            let authorization_server = advertised_issuer.unwrap_or(candidate_url.as_str());
            let metadata = if candidate_url.path().contains("/.well-known/") {
                let Some(derived_issuer) =
                    Self::expected_issuer_for_authorization_metadata_url(&candidate_url)
                else {
                    warn!(
                        "rejecting authorization server metadata URL `{candidate_url}`: no issuer can be derived from its path"
                    );
                    continue;
                };
                let expected_issuer = advertised_issuer
                    .and_then(|advertised| {
                        Self::advertised_issuer_for_authorization_metadata_url(
                            advertised,
                            &derived_issuer,
                        )
                    })
                    .unwrap_or(derived_issuer);
                self.fetch_authorization_metadata(&candidate_url, &expected_issuer)
                    .await?
            } else {
                // Discovery URL construction removes a non-root trailing slash. Keep the issuer
                // advertised by protected resource metadata for the exact RFC 8414 comparison.
                self.try_discover_oauth_server(&candidate_url, Some(authorization_server))
                    .await?
            };

            if let Some(metadata) = metadata {
                protected_resource.authorization_server = Some(authorization_server.to_string());
                return Ok((protected_resource, Some(metadata)));
            }
        }

        // Falling back to the base url would send the user somewhere the resource
        // never named.
        Err(AuthError::AuthorizationServersUnavailable {
            resource_metadata_url: resource_metadata_url.clone(),
            authorization_servers: candidates,
        })
    }

    fn validate_resource_metadata_resource(
        &self,
        metadata: &ResourceServerMetadata,
    ) -> Result<(), Box<ProtectedResourceMetadataInvalidReason>> {
        let Some(resource) = metadata.resource.as_deref() else {
            return Err(Box::new(
                ProtectedResourceMetadataInvalidReason::MissingResource,
            ));
        };

        let Ok(resource_url) = Url::parse(resource) else {
            return Err(Box::new(
                ProtectedResourceMetadataInvalidReason::ResourceNotAUrl {
                    resource: resource.to_owned(),
                },
            ));
        };

        if resource_url.fragment().is_some() {
            return Err(Box::new(
                ProtectedResourceMetadataInvalidReason::ResourceHasFragment {
                    resource: resource_url,
                },
            ));
        }

        if !Self::is_resource_identifier_valid(&self.base_url, &resource_url) {
            return Err(Box::new(
                ProtectedResourceMetadataInvalidReason::ResourceMismatch {
                    reference: self.base_url.clone(),
                    permitted: resource_url,
                },
            ));
        }

        Ok(())
    }

    fn is_resource_identifier_valid(expected: &Url, actual: &Url) -> bool {
        if expected == actual {
            return true;
        }

        if expected.scheme() != actual.scheme()
            || expected.host_str() != actual.host_str()
            || expected.port_or_known_default() != actual.port_or_known_default()
        {
            return false;
        }

        let expected_path = expected.path();
        let actual_path = actual.path();

        // Query parameters may carry transport hints rather than resource identity.
        if expected_path == actual_path {
            return true;
        }

        expected_path.starts_with(actual_path)
            && (actual_path.ends_with('/')
                || expected_path.as_bytes().get(actual_path.len()) == Some(&b'/'))
    }

    /// Look for the protected resource metadata document, reading it where it is
    /// found so that a candidate answering with something else only costs that
    /// candidate.
    async fn discover_resource_metadata(
        &self,
        probe: ResourceProbe,
    ) -> Result<Option<(Url, ResourceServerMetadata)>, AuthError> {
        // A url the resource points at can also be one of the well-known candidates.
        let mut requested = HashSet::new();

        match probe {
            ResourceProbe::First => {
                if let Some(found) = self.advertised_resource_metadata(&mut requested).await? {
                    return Ok(Some(found));
                }
                // Nothing was published there. The well-known candidates are reached from
                // the base url rather than from that pointer, so they are still worth trying.
                self.well_known_resource_metadata(&mut requested).await
            }
            ResourceProbe::LastResort => {
                let well_known = self.well_known_resource_metadata(&mut requested).await;
                if let Ok(Some((_, metadata))) = &well_known
                    && self.names_base_url(metadata)
                {
                    return well_known;
                }
                // A document for a parent path may be meant for another resource on the
                // same host, and a failed guess says nothing about the url the resource
                // advertises, so the resource is asked before either is settled on.
                match self.advertised_resource_metadata(&mut requested).await {
                    Ok(Some(found)) => Ok(Some(found)),
                    Ok(None) => well_known,
                    // A well-known failure came first, so it is the one reported.
                    Err(error) => well_known.and(Err(error)),
                }
            }
        }
    }

    /// Whether validated metadata names the base url itself rather than a parent path.
    fn names_base_url(&self, metadata: &ResourceServerMetadata) -> bool {
        metadata
            .resource
            .as_deref()
            .and_then(|resource| Url::parse(resource).ok())
            .is_some_and(|resource| resource.path() == self.base_url.path())
    }

    /// Ask the resource endpoint for a challenge and read the document it points at.
    async fn advertised_resource_metadata(
        &self,
        requested: &mut HashSet<Url>,
    ) -> Result<Option<(Url, ResourceServerMetadata)>, AuthError> {
        let Some(advertised_url) = self.probe_resource_endpoint_for_challenge().await? else {
            return Ok(None);
        };
        // Read it even when it was already tried as a guess: only an advertised url
        // makes a document that is not this resource's an error.
        requested.insert(advertised_url.clone());
        let metadata = self
            .fetch_resource_metadata_from_url(
                &advertised_url,
                ResourceMetadataUrlOrigin::Advertised,
            )
            .await?;
        Ok(metadata.map(|metadata| (advertised_url, metadata)))
    }

    /// Read the document from the well-known locations derived from the base url.
    /// https://www.rfc-editor.org/rfc/rfc9728.html#name-obtaining-protected-resourc
    async fn well_known_resource_metadata(
        &self,
        requested: &mut HashSet<Url>,
    ) -> Result<Option<(Url, ResourceServerMetadata)>, AuthError> {
        for candidate_path in
            Self::well_known_paths(self.base_url.path(), "oauth-protected-resource")
        {
            let mut candidate_url = self.base_url.clone();
            candidate_url.set_query(None);
            candidate_url.set_fragment(None);
            candidate_url.set_path(&candidate_path);

            if !requested.insert(candidate_url.clone()) {
                continue;
            }

            let response = self
                .discovery_get(&candidate_url)
                .await
                .map_err(|error| Self::discovery_failed(&candidate_url, error))?;

            match response.status() {
                // The candidate url is the document itself, so read the body here
                // instead of requesting the same url again.
                StatusCode::OK => {
                    if let Some(metadata) = self.read_resource_metadata(
                        &candidate_url,
                        response.body(),
                        ResourceMetadataUrlOrigin::WellKnownGuess,
                    )? {
                        return Ok(Some((candidate_url, metadata)));
                    }
                }
                StatusCode::UNAUTHORIZED => {
                    let Some(pointer_url) = self
                        .extract_www_authenticate_challenge(&response)
                        .await
                        .and_then(|params| params.resource_metadata_url)
                    else {
                        continue;
                    };
                    if !requested.insert(pointer_url.clone()) {
                        continue;
                    }
                    // Found on a url this run guessed at, so a wrong answer only rules
                    // out the pointer.
                    if let Some(metadata) = self
                        .fetch_resource_metadata_from_url(
                            &pointer_url,
                            ResourceMetadataUrlOrigin::WellKnownGuess,
                        )
                        .await?
                    {
                        return Ok(Some((pointer_url, metadata)));
                    }
                }
                status => debug!("resource metadata probe returned unexpected status: {status}"),
            }
        }

        Ok(None)
    }

    /// Probe the resource itself, looking only for a `WWW-Authenticate` challenge
    /// that carries a `resource_metadata` pointer.
    ///
    /// A 200 here says nothing about metadata. RFC 9728 publishes the document at
    /// the well-known URI and advertises it through the challenge parameter, so the
    /// resource answering its own GET is not the document and must not end
    /// discovery before the well-known candidates are tried.
    /// https://www.rfc-editor.org/rfc/rfc9728.html#name-use-of-www-authenticate-for
    async fn probe_resource_endpoint_for_challenge(&self) -> Result<Option<Url>, AuthError> {
        let response = self
            .discovery_get(&self.base_url)
            .await
            .map_err(|error| Self::discovery_failed(&self.base_url, error))?;

        if response.status() == StatusCode::UNAUTHORIZED {
            let challenge = self.extract_www_authenticate_challenge(&response).await;
            self.record_initial_challenge_scope(challenge.as_ref())
                .await;
            return Ok(challenge.and_then(|params| params.resource_metadata_url));
        }

        self.record_initial_challenge_scope(None).await;
        debug!(
            "resource endpoint probe returned {}, no WWW-Authenticate pointer to follow",
            response.status()
        );
        Ok(None)
    }

    async fn extract_www_authenticate_challenge(
        &self,
        response: &HttpResponse,
    ) -> Option<WWWAuthenticateParams> {
        let mut scope_only_challenge = None;
        for value in response.headers().get_all(WWW_AUTHENTICATE).iter() {
            let Ok(value_str) = value.to_str() else {
                continue;
            };
            let params = Self::extract_www_authenticate_params(
                value_str,
                &self.base_url,
                self.allow_private_metadata_addresses,
            );
            if params.resource_metadata_url.is_some() {
                self.record_challenge_scope(&params).await;
                return Some(params);
            }
            // Scope-only challenges guide initial selection, but do not seed the
            // cumulative selector or override the header used for discovery.
            if scope_only_challenge.is_none() && params.scope.is_some() {
                scope_only_challenge = Some(params);
            }
        }

        scope_only_challenge
    }

    async fn fetch_resource_metadata_from_url(
        &self,
        resource_metadata_url: &Url,
        origin: ResourceMetadataUrlOrigin,
    ) -> Result<Option<ResourceServerMetadata>, AuthError> {
        debug!(
            "resource metadata discovery url: {:?}",
            resource_metadata_url
        );
        let response = self
            .discovery_get(resource_metadata_url)
            .await
            .map_err(|error| Self::discovery_failed(resource_metadata_url, error))?;

        if response.status() != StatusCode::OK {
            debug!(
                "resource metadata request returned non-200: {}",
                response.status()
            );
            return Ok(None);
        }

        self.read_resource_metadata(resource_metadata_url, response.body(), origin)
    }

    /// Read a response body as this resource's protected resource metadata.
    ///
    /// A body that is not that document rules out the url it came from, and where
    /// that url came from decides whether ruling it out leaves anything to try.
    fn read_resource_metadata(
        &self,
        resource_metadata_url: &Url,
        body: &[u8],
        origin: ResourceMetadataUrlOrigin,
    ) -> Result<Option<ResourceServerMetadata>, AuthError> {
        let metadata = match serde_json::from_slice::<ResourceServerMetadata>(body) {
            Ok(metadata) => metadata,
            Err(e) => {
                debug!("failed to parse resource metadata as JSON: {}", e);
                return Ok(None);
            }
        };

        // Every field of `ResourceServerMetadata` is optional, so an unrelated JSON
        // object deserializes into an all-`None` value and then fails validation
        // fatally. RFC 9728 requires `resource`, and MCP requires an authorization
        // server reference, so a document carrying neither is not a protected
        // resource metadata document.
        if metadata.resource.is_none()
            && metadata.authorization_server.is_none()
            && metadata.authorization_servers.is_none()
        {
            return match origin {
                // The server named this url, so there is nothing better to move on
                // to: the alternatives all drop the resource binding the document
                // was supposed to carry. Report it instead.
                ResourceMetadataUrlOrigin::Advertised => {
                    Err(AuthError::ProtectedResourceMetadataInvalid {
                        url: resource_metadata_url.clone(),
                        reason: Box::new(
                            ProtectedResourceMetadataInvalidReason::NotAMetadataDocument,
                        ),
                    })
                }
                // Nothing advertised this url, so its answer only rules out this
                // candidate.
                ResourceMetadataUrlOrigin::WellKnownGuess => {
                    debug!(
                        "response at {resource_metadata_url} is not a protected resource metadata document"
                    );
                    Ok(None)
                }
            };
        }

        // Carrying those fields only makes the body a metadata document; validation
        // is what makes it this resource's. Both answers rule out the url the same
        // way, so both are read the same way.
        if let Err(reason) = self.validate_resource_metadata_resource(&metadata) {
            return match origin {
                ResourceMetadataUrlOrigin::Advertised => {
                    Err(AuthError::ProtectedResourceMetadataInvalid {
                        url: resource_metadata_url.clone(),
                        reason,
                    })
                }
                ResourceMetadataUrlOrigin::WellKnownGuess => {
                    debug!(
                        "document at {resource_metadata_url} is not this resource's metadata: {reason}"
                    );
                    Ok(None)
                }
            };
        }

        Ok(Some(metadata))
    }

    fn discovery_failed(url: &Url, error: OAuthHttpClientError) -> AuthError {
        AuthError::DiscoveryRequestFailed {
            url: url.clone(),
            source: error,
        }
    }

    async fn discovery_request(
        &self,
        request: OAuthHttpRequest,
    ) -> Result<HttpResponse, OAuthHttpClientError> {
        let response = self.http_client.execute(request).await?;
        let status = response.status();
        if status.is_server_error()
            || matches!(
                status,
                StatusCode::REQUEST_TIMEOUT | StatusCode::TOO_EARLY | StatusCode::TOO_MANY_REQUESTS
            )
        {
            return Err(Box::new(OAuthHttpError::UnexpectedStatus(status)));
        }
        Ok(response)
    }

    async fn discovery_get(&self, url: &Url) -> Result<HttpResponse, OAuthHttpClientError> {
        let mut current_url = url.clone();
        for _ in 0..MAX_OAUTH_REDIRECTS {
            let request = oauth2::http::Request::builder()
                .method("GET")
                .uri(current_url.as_str())
                .header(HEADER_MCP_PROTOCOL_VERSION, "2024-11-05")
                .body(Vec::new())
                .map_err(|error| Box::new(error) as OAuthHttpClientError)?;
            let response = self
                .discovery_request(OAuthHttpRequest::new(
                    request,
                    OAuthHttpRedirectPolicy::Stop,
                ))
                .await?;

            if !response.status().is_redirection() {
                return Ok(response);
            }

            let Some(location) = response.headers().get(LOCATION) else {
                return Ok(response);
            };
            let location = location
                .to_str()
                .map_err(|error| Box::new(error) as OAuthHttpClientError)?;
            let next_url = current_url
                .join(location)
                .map_err(|error| Box::new(error) as OAuthHttpClientError)?;

            if Self::is_http_url(&next_url) && Self::is_same_origin(&current_url, &next_url) {
                current_url = next_url;
                continue;
            }

            return Err(Box::new(OAuthHttpError::CrossOriginRedirect(next_url)));
        }

        Err(Box::new(OAuthHttpError::TooManyRedirects(
            MAX_OAUTH_REDIRECTS,
        )))
    }

    /// extract parameters from WWW-Authenticate header (resource_metadata and scope)
    fn extract_www_authenticate_params(
        header: &str,
        base_url: &Url,
        allow_private: bool,
    ) -> WWWAuthenticateParams {
        let mut params = WWWAuthenticateParams::default();
        let header_lowercase = header.to_ascii_lowercase();

        // extract resource_metadata
        let mut search_offset = 0;
        let resource_key = "resource_metadata=";
        while let Some(pos) = header_lowercase[search_offset..].find(resource_key) {
            let global_pos = search_offset + pos + resource_key.len();
            let value_slice = &header[global_pos..];
            if let Some((value, consumed)) = Self::parse_next_header_value(value_slice) {
                if let Some(url) =
                    Self::resolve_resource_metadata_url(&value, base_url, allow_private)
                {
                    params.resource_metadata_url = Some(url);
                    break;
                }
                search_offset = global_pos + consumed;
                continue;
            } else {
                break;
            }
        }

        // extract scope
        let scope_key = "scope=";
        if let Some(pos) = header_lowercase.find(scope_key) {
            let global_pos = pos + scope_key.len();
            let value_slice = &header[global_pos..];
            if let Some((value, _consumed)) = Self::parse_next_header_value(value_slice) {
                params.scope = Some(value);
            }
        }

        // extract error
        let error_key = "error=";
        if let Some(pos) = header_lowercase.find(error_key) {
            let global_pos = pos + error_key.len();
            let value_slice = &header[global_pos..];
            if let Some((value, _consumed)) = Self::parse_next_header_value(value_slice) {
                params.error = Some(value);
            }
        }

        // extract error_description
        let desc_key = "error_description=";
        if let Some(pos) = header_lowercase.find(desc_key) {
            let global_pos = pos + desc_key.len();
            let value_slice = &header[global_pos..];
            if let Some((value, _consumed)) = Self::parse_next_header_value(value_slice) {
                params.error_description = Some(value);
            }
        }

        params
    }

    /// Parses an authentication parameter value from a `WWW-Authenticate` header fragment.
    /// The header fragment should start with the header value after the `=` character and then
    /// reads until the value ends.
    ///
    /// Returns the extracted value together with the number of bytes consumed from the provided
    /// fragment. Quoted values support escaped characters (e.g. `\"`). The parser skips leading
    /// whitespace before reading either a quoted or token value. If no well-formed value is found,
    /// `None` is returned.
    fn parse_next_header_value(header_fragment: &str) -> Option<(String, usize)> {
        let trimmed = header_fragment.trim_start();
        let leading_ws = header_fragment.len() - trimmed.len();

        if let Some(stripped) = trimmed.strip_prefix('"') {
            let mut escaped = false;
            let mut result = String::new();
            #[allow(clippy::manual_strip)]
            for (idx, ch) in stripped.char_indices() {
                if escaped {
                    result.push(ch);
                    escaped = false;
                    continue;
                }
                match ch {
                    '\\' => escaped = true,
                    '"' => return Some((result, leading_ws + idx + 2)),
                    _ => result.push(ch),
                }
            }
            None
        } else {
            let end = trimmed
                .find(|c: char| c == ',' || c == ';' || c.is_whitespace())
                .unwrap_or(trimmed.len());
            Some((trimmed[..end].to_string(), leading_ws + end))
        }
    }

    // -- Client Credentials flow (SEP-1046) --

    /// Validate that the authorization server metadata supports the requested
    /// client credentials authentication method.
    ///
    /// For `client_secret_post`, checks `token_endpoint_auth_methods_supported`.
    /// For `private_key_jwt`, additionally checks `token_endpoint_auth_signing_alg_values_supported`.
    /// When the metadata field is absent, the method is permissive (assumes support).
    pub fn validate_client_credentials_metadata(
        &self,
        config: &ClientCredentialsConfig,
    ) -> Result<(), AuthError> {
        let Some(metadata) = self.metadata.as_ref() else {
            return Ok(());
        };

        if let Some(methods) = metadata
            .additional_fields
            .get("token_endpoint_auth_methods_supported")
            .and_then(|v| v.as_array())
        {
            let is_supported = match config {
                ClientCredentialsConfig::ClientSecret { .. } => {
                    // Accept either client_secret_post (request body) or
                    // client_secret_basic (HTTP Basic) per the MCP auth spec.
                    methods.iter().any(|m| {
                        matches!(
                            m.as_str(),
                            Some("client_secret_post") | Some("client_secret_basic")
                        )
                    })
                }
                #[cfg(feature = "auth-client-credentials-jwt")]
                ClientCredentialsConfig::PrivateKeyJwt { .. } => methods
                    .iter()
                    .any(|m| m.as_str() == Some("private_key_jwt")),
            };
            if !is_supported {
                let required_method = config.auth_method();
                let supported: Vec<&str> = methods.iter().filter_map(|m| m.as_str()).collect();
                return Err(AuthError::ClientCredentialsError(format!(
                    "Authorization server does not support auth method '{}'. Supported: {:?}",
                    required_method, supported
                )));
            }
        }

        #[cfg(feature = "auth-client-credentials-jwt")]
        if let ClientCredentialsConfig::PrivateKeyJwt {
            signing_algorithm, ..
        } = config
            && let Some(algs) = metadata
                .additional_fields
                .get("token_endpoint_auth_signing_alg_values_supported")
                .and_then(|v| v.as_array())
        {
            let alg_str = signing_algorithm.as_str();
            if !algs.iter().any(|a| a.as_str() == Some(alg_str)) {
                let supported: Vec<&str> = algs.iter().filter_map(|a| a.as_str()).collect();
                return Err(AuthError::ClientCredentialsError(format!(
                    "Authorization server does not support signing algorithm '{}'. Supported: {:?}",
                    alg_str, supported
                )));
            }
        }

        Ok(())
    }

    /// Configure the OAuth2 client for the client credentials flow.
    ///
    /// Selects `client_secret_post` (request body) by default. Switches to
    /// `client_secret_basic` (HTTP Basic) only when the server advertises that
    /// method exclusively. For `PrivateKeyJwt`, no OAuth client state is needed
    /// here; the token request is built manually in `exchange_client_credentials_jwt`.
    pub fn configure_client_credentials(
        &mut self,
        config: &ClientCredentialsConfig,
    ) -> Result<(), AuthError> {
        let metadata = self
            .metadata
            .as_ref()
            .ok_or(AuthError::NoAuthorizationSupport)?;
        self.check_expected_issuer(metadata)?;

        let token_url = TokenUrl::new(metadata.token_endpoint.clone())
            .map_err(|e| AuthError::OAuthError(format!("Invalid token URL: {}", e)))?;

        // auth_url is required by the type but won't be used for client credentials
        let auth_url = AuthUrl::new(metadata.authorization_endpoint.clone())
            .map_err(|e| AuthError::OAuthError(format!("Invalid authorization URL: {}", e)))?;
        // recorded as in configure_client, so no requirement is left over from
        // a client configured earlier
        let authorization_on_other_origin = !Self::authorization_endpoint_shares_origin(
            auth_url.url(),
            metadata.issuer.as_deref(),
            token_url.url(),
        );

        let client_id = ClientId::new(config.client_id().to_string());

        let mut client_builder: OAuthClient = oauth2::Client::new(client_id)
            .set_auth_uri(auth_url)
            .set_token_uri(token_url);

        match config {
            ClientCredentialsConfig::ClientSecret { client_secret, .. } => {
                client_builder =
                    client_builder.set_client_secret(ClientSecret::new(client_secret.clone()));
                // Use client_secret_basic (HTTP Basic) when that is the only method
                // the server advertises; fall back to client_secret_post (request body).
                let only_basic = metadata
                    .additional_fields
                    .get("token_endpoint_auth_methods_supported")
                    .and_then(|v| v.as_array())
                    .map(|arr| {
                        let (has_basic, has_post) =
                            arr.iter()
                                .fold((false, false), |(b, p), m| match m.as_str() {
                                    Some("client_secret_basic") => (true, p),
                                    Some("client_secret_post") => (b, true),
                                    _ => (b, p),
                                });
                        has_basic && !has_post
                    })
                    .unwrap_or_default();
                if !only_basic {
                    client_builder = client_builder.set_auth_type(AuthType::RequestBody);
                }
            }
            #[cfg(feature = "auth-client-credentials-jwt")]
            ClientCredentialsConfig::PrivateKeyJwt { .. } => {
                // For JWT, client identity comes from the assertion's `sub` claim.
                // The request is built manually in exchange_client_credentials_jwt to
                // ensure client_id is not included in the body per RFC 7523 §3.
            }
        }

        self.client_issuer = metadata.issuer.clone();
        self.client_advertises_response_issuer = Self::requires_response_issuer(metadata);
        self.client_authorization_on_other_origin = authorization_on_other_origin;
        self.oauth_client = Some(client_builder);
        Ok(())
    }

    /// Exchange client credentials for an access token (SEP-1046).
    ///
    /// For `ClientSecret`: sends credentials in the request body (or Authorization header
    /// for `client_secret_basic`) with scopes and resource.
    /// For `PrivateKeyJwt`: builds the request manually (no `client_id` in body per RFC 7523 §3).
    pub async fn exchange_client_credentials(
        &self,
        config: &ClientCredentialsConfig,
    ) -> Result<OAuthTokenResponse, AuthError> {
        // The MCP auth spec requires the `resource` parameter in all token requests.
        if config.resource().is_none() {
            return Err(AuthError::ClientCredentialsError(
                "resource parameter is required by the MCP auth spec".to_string(),
            ));
        }

        // For private_key_jwt, use a separate path that omits client_id from the request
        // body, as required by RFC 7523 §3 (client is identified by the JWT `sub` claim).
        #[cfg(feature = "auth-client-credentials-jwt")]
        if matches!(config, ClientCredentialsConfig::PrivateKeyJwt { .. }) {
            return self.exchange_client_credentials_jwt(config).await;
        }

        let oauth_client = self
            .oauth_client
            .as_ref()
            .ok_or_else(|| AuthError::InternalError("OAuth client not configured".to_string()))?;

        let mut request = oauth_client.exchange_client_credentials();

        for scope in config.scopes() {
            request = request.add_scope(Scope::new(scope.clone()));
        }

        if let Some(resource) = config.resource() {
            request = request.add_extra_param("resource", resource);
        }

        let token_result = match request
            .request_async(&OAuth2HttpClient {
                client: self.http_client.as_ref(),
                redirect_policy: OAuthHttpRedirectPolicy::Stop,
            })
            .await
        {
            Ok(token) => token,
            Err(RequestTokenError::Parse(_, body)) => {
                match serde_json::from_slice::<OAuthTokenResponse>(&body) {
                    Ok(parsed) => {
                        warn!(
                            "client credentials token exchange failed to parse completely but included a valid token response. Accepting it."
                        );
                        parsed
                    }
                    Err(parse_err) => {
                        return Err(AuthError::ClientCredentialsError(format!(
                            "Token exchange parse error: {}",
                            parse_err
                        )));
                    }
                }
            }
            Err(e) => {
                return Err(AuthError::ClientCredentialsError(format!(
                    "Token exchange failed: {}",
                    e
                )));
            }
        };

        debug!("client credentials token result: {:?}", token_result);

        let granted_scopes: Vec<String> = token_result
            .scopes()
            .map(|scopes| scopes.iter().map(|s| s.to_string()).collect())
            .unwrap_or_default();

        *self.current_scopes.write().await = granted_scopes.clone();

        let client_id = config.client_id().to_string();
        let stored = StoredCredentials {
            client_id,
            token_response: Some(token_result.clone()),
            granted_scopes,
            token_received_at: Some(Self::now_epoch_secs()),
            issuer: self.client_server(oauth_client),
        };
        self.credential_store.save(stored).await?;

        Ok(token_result)
    }

    /// Exchange client credentials using a JWT assertion (RFC 7523).
    ///
    /// Builds the token request manually so that `client_id` is **not** included in the
    /// request body; client identity is conveyed solely by the `sub` claim in the assertion.
    #[cfg(feature = "auth-client-credentials-jwt")]
    async fn exchange_client_credentials_jwt(
        &self,
        config: &ClientCredentialsConfig,
    ) -> Result<OAuthTokenResponse, AuthError> {
        let ClientCredentialsConfig::PrivateKeyJwt {
            client_id,
            signing_key,
            signing_algorithm,
            token_endpoint_audience,
            scopes,
            resource,
        } = config
        else {
            return Err(AuthError::InternalError(
                "expected PrivateKeyJwt config".to_string(),
            ));
        };

        let metadata = self
            .metadata
            .as_ref()
            .ok_or(AuthError::NoAuthorizationSupport)?;
        self.check_expected_issuer(metadata)?;

        let token_endpoint_url = url::Url::parse(&metadata.token_endpoint).map_err(|e| {
            AuthError::ClientCredentialsError(format!(
                "Invalid token endpoint URL in authorization metadata: {e}"
            ))
        })?;
        if !is_allowed_client_credentials_endpoint(&self.base_url, &token_endpoint_url) {
            return Err(AuthError::ClientCredentialsError(
                "Insecure token endpoint URL: HTTPS is required for client credentials flow"
                    .to_string(),
            ));
        }

        let audience =
            client_authentication_audience(metadata, token_endpoint_audience.as_deref())?;

        let assertion =
            Self::build_jwt_assertion(client_id, audience, signing_key, *signing_algorithm)?;

        let scope_str = scopes.join(" ");
        let mut serializer = url::form_urlencoded::Serializer::new(String::new());
        serializer.append_pair("grant_type", "client_credentials");
        serializer.append_pair(
            "client_assertion_type",
            "urn:ietf:params:oauth:client-assertion-type:jwt-bearer",
        );
        serializer.append_pair("client_assertion", &assertion);
        if !scope_str.is_empty() {
            serializer.append_pair("scope", &scope_str);
        }
        if let Some(res) = resource.as_deref() {
            serializer.append_pair("resource", res);
        }
        let body_str = serializer.finish();

        let request = oauth2::http::Request::builder()
            .method("POST")
            .uri(token_endpoint_url.as_str())
            .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(body_str.into_bytes())
            .map_err(|error| AuthError::ClientCredentialsError(error.to_string()))?;
        let response = self
            .http_client
            .execute(OAuthHttpRequest::new(
                request,
                OAuthHttpRedirectPolicy::Stop,
            ))
            .await
            .map_err(|e| {
                AuthError::ClientCredentialsError(format!("Token exchange request failed: {e}"))
            })?;

        let status = response.status();
        let body = response.body();

        if !status.is_success() {
            let msg = if let Ok(v) = serde_json::from_slice::<serde_json::Value>(body) {
                let error = v.get("error").and_then(|e| e.as_str()).unwrap_or("unknown");
                let desc = v
                    .get("error_description")
                    .and_then(|d| d.as_str())
                    .unwrap_or("");
                format!("Token exchange failed: {error}: {desc}")
            } else {
                format!("Token exchange failed: HTTP {status}")
            };
            return Err(AuthError::ClientCredentialsError(msg));
        }

        let token_result = serde_json::from_slice::<OAuthTokenResponse>(body).map_err(|e| {
            AuthError::ClientCredentialsError(format!("Failed to parse token response: {e}"))
        })?;

        debug!("client credentials JWT token result: {:?}", token_result);

        let granted_scopes: Vec<String> = token_result
            .scopes()
            .map(|scopes| scopes.iter().map(|s| s.to_string()).collect())
            .unwrap_or_default();

        *self.current_scopes.write().await = granted_scopes.clone();

        let stored = StoredCredentials {
            client_id: client_id.clone(),
            token_response: Some(token_result.clone()),
            granted_scopes,
            token_received_at: Some(Self::now_epoch_secs()),
            issuer: self.metadata_server(),
        };
        self.credential_store.save(stored).await?;

        Ok(token_result)
    }

    /// Build a JWT assertion per RFC 7523 for private_key_jwt authentication.
    #[cfg(feature = "auth-client-credentials-jwt")]
    fn build_jwt_assertion(
        client_id: &str,
        audience: &str,
        signing_key: &[u8],
        algorithm: JwtSigningAlgorithm,
    ) -> Result<String, AuthError> {
        use serde_json::json;

        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();

        let jti = uuid::Uuid::new_v4().to_string();

        let claims = json!({
            "iss": client_id,
            "sub": client_id,
            "aud": audience,
            "iat": now,
            "exp": now + 300, // 5 minutes
            "jti": jti,
        });

        let header = client_authentication_header(algorithm);
        let encoding_key = jsonwebtoken::EncodingKey::from_rsa_pem(signing_key).or_else(|_| {
            jsonwebtoken::EncodingKey::from_ec_pem(signing_key).map_err(|e| {
                AuthError::JwtSigningError(format!("Failed to parse signing key: {}", e))
            })
        })?;

        jsonwebtoken::encode(&header, &claims, &encoding_key)
            .map_err(|e| AuthError::JwtSigningError(format!("Failed to sign JWT: {}", e)))
    }
}

/// Parameters returned by an OAuth authorization redirect.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct AuthorizationCallback {
    pub code: String,
    pub csrf_token: String,
    pub issuer: Option<String>,
}

impl AuthorizationCallback {
    /// Parse an OAuth redirect URL and extract `code`, `state`, and optional RFC 9207 `iss`.
    pub fn from_redirect_url(url: &str) -> Result<Self, AuthError> {
        let url = Url::parse(url)?;
        let mut code = None;
        let mut csrf_token = None;
        let mut issuer = None;

        for (key, value) in url.query_pairs() {
            match key.as_ref() {
                "code" => code = Some(value.into_owned()),
                "state" => csrf_token = Some(value.into_owned()),
                "iss" => issuer = Some(value.into_owned()),
                _ => {}
            }
        }

        let code = code.ok_or_else(|| {
            AuthError::AuthorizationFailed("Authorization callback missing code".to_string())
        })?;
        let csrf_token = csrf_token.ok_or_else(|| {
            AuthError::AuthorizationFailed("Authorization callback missing state".to_string())
        })?;

        Ok(Self {
            code,
            csrf_token,
            issuer,
        })
    }
}

/// oauth2 authorization session, for guiding user to complete the authorization process
#[non_exhaustive]
pub struct AuthorizationSession {
    pub auth_manager: AuthorizationManager,
    pub auth_url: String,
    pub redirect_uri: String,
}

impl AuthorizationSession {
    /// Create a new authorization session, selecting a client registration
    /// mechanism per the [MCP authorization specification](https://modelcontextprotocol.io/specification/2026-07-28/basic/authorization/client-registration)
    /// priority order:
    ///
    /// 1. Pre-registered client information
    ///    ([`AuthorizationRequest::with_preregistered_client`]), when available
    /// 2. Client ID Metadata Documents
    ///    ([`AuthorizationRequest::with_client_metadata_url`]), when the
    ///    authorization server advertises `client_id_metadata_document_supported`
    /// 3. Dynamic Client Registration, when the authorization server
    ///    advertises a `registration_endpoint`
    ///
    /// The manager must already have discovered authorization server metadata.
    /// If `request.scopes` is empty, scopes are selected using the SDK's
    /// configured scope-selection policy.
    ///
    /// On failure, the manager is returned alongside the error so callers can
    /// retry without losing the original configuration and stores.
    // Boxing the error would break the public API.
    #[allow(clippy::result_large_err)]
    pub async fn new(
        mut auth_manager: AuthorizationManager,
        request: AuthorizationRequest,
    ) -> Result<Self, (AuthorizationManager, AuthError)> {
        match Self::prepare(&mut auth_manager, request).await {
            Ok((auth_url, redirect_uri)) => Ok(Self {
                auth_manager,
                auth_url,
                redirect_uri,
            }),
            Err(e) => Err((auth_manager, e)),
        }
    }

    /// Configure a client on `auth_manager` and return the authorization URL
    /// and redirect URI, leaving the manager in place.
    async fn prepare(
        auth_manager: &mut AuthorizationManager,
        mut request: AuthorizationRequest,
    ) -> Result<(String, String), AuthError> {
        if request.client_secret.is_some() && request.client_id.is_none() {
            return Err(AuthError::RegistrationFailed(
                "client_secret was provided without a pre-registered client_id; \
                 pair with_client_secret with with_preregistered_client"
                    .to_string(),
            ));
        }

        if request.scopes.is_empty() {
            request.scopes = if request.use_initial_scopes {
                auth_manager.select_initial_scopes(&[]).await
            } else {
                auth_manager.select_scopes(None, &[])
            };
        } else {
            auth_manager.add_offline_access_if_supported(&mut request.scopes);
        }

        if request.application_type.is_some() {
            auth_manager.application_type = request.application_type.clone();
        }

        let redirect_uri = request.redirect_uri.clone();
        let scopes = request.scopes.clone();
        let scope_refs: Vec<&str> = scopes.iter().map(|s| s.as_str()).collect();

        let supports_url_based_client_id = auth_manager
            .metadata
            .as_ref()
            .and_then(|m| {
                m.additional_fields
                    .get("client_id_metadata_document_supported")
            })
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        // 1. pre-registered client information takes priority over everything else
        let config = if let Some(client_id) = &request.client_id {
            OAuthClientConfig {
                client_id: client_id.clone(),
                client_secret: request.client_secret.clone(),
                scopes: scopes.clone(),
                redirect_uri: redirect_uri.clone(),
                application_type: request.application_type.clone(),
            }
        // 2. CIMD (SEP-991), when the server advertises support and the client hosts a metadata document
        } else if let Some(client_metadata_url) = request.client_metadata_url.as_deref()
            && supports_url_based_client_id
        {
            if !is_client_id_metadata_url(client_metadata_url) {
                return Err(AuthError::RegistrationFailed(
                    "client_metadata_url must be a valid HTTPS URL with a non-root pathname \
                     and no username, password, fragment, dot segments or encoded slashes"
                        .to_string(),
                ));
            }
            // SEP-991: URL-based Client IDs - use URL as client_id directly.
            // SEP-837: match the hosted client-metadata.json application_type ("native")
            OAuthClientConfig {
                client_id: client_metadata_url.to_string(),
                client_secret: None,
                scopes: scopes.clone(),
                redirect_uri: redirect_uri.clone(),
                application_type: Some(
                    request
                        .application_type
                        .clone()
                        .unwrap_or_else(|| DEFAULT_APPLICATION_TYPE.to_string()),
                ),
            }
        // 3. fall back to dynamic client registration
        } else {
            match auth_manager
                .register_client(
                    request.client_name.as_deref().unwrap_or("MCP Client"),
                    &redirect_uri,
                    &scope_refs,
                )
                .await
            {
                Ok(config) => config,
                Err(e) => {
                    return Err(AuthError::RegistrationFailed(format!(
                        "Dynamic registration failed: {}",
                        e
                    )));
                }
            }
        };

        // reset client config
        auth_manager.configure_client(config)?;
        let auth_url = auth_manager.get_authorization_url(&scope_refs).await?;

        Ok((auth_url, redirect_uri))
    }

    /// create session for scope upgrade flow (existing manager + pre-computed auth url)
    pub fn for_scope_upgrade(
        auth_manager: AuthorizationManager,
        auth_url: String,
        redirect_uri: &str,
    ) -> Self {
        Self {
            auth_manager,
            auth_url,
            redirect_uri: redirect_uri.to_string(),
        }
    }

    /// get client_id and credentials
    pub async fn get_credentials(&self) -> Result<Credentials, AuthError> {
        self.auth_manager.get_credentials().await
    }

    /// get authorization url
    pub fn get_authorization_url(&self) -> &str {
        &self.auth_url
    }

    /// handle authorization code callback without its `iss` parameter
    ///
    /// This fails with [`AuthError::AuthorizationServerMissingIssuer`] when the
    /// authorization server requires `iss`, so prefer
    /// [`Self::handle_callback_url`]. See
    /// [`AuthorizationManager::exchange_code_for_token_with_issuer`] for when
    /// the callback is refused.
    pub async fn handle_callback(
        &self,
        code: &str,
        csrf_token: &str,
    ) -> Result<OAuthTokenResponse, AuthError> {
        self.handle_callback_with_issuer(code, csrf_token, None)
            .await
    }

    /// handle authorization code callback, checking its RFC 9207
    /// authorization response issuer (`iss`); pass `None` when the callback
    /// has none
    ///
    /// See [`AuthorizationManager::exchange_code_for_token_with_issuer`] for
    /// when the callback is refused, including when it has no `iss`.
    pub async fn handle_callback_with_issuer(
        &self,
        code: &str,
        csrf_token: &str,
        issuer: Option<&str>,
    ) -> Result<OAuthTokenResponse, AuthError> {
        self.auth_manager
            .exchange_code_for_token_inner(code, csrf_token, issuer, Some(&self.redirect_uri))
            .await
    }

    /// handle an OAuth redirect URL, reading its `code`, `state` and RFC 9207
    /// `iss` parameters
    ///
    /// See [`AuthorizationManager::exchange_code_for_token_with_issuer`] for
    /// when the callback is refused.
    pub async fn handle_callback_url(
        &self,
        callback_url: &str,
    ) -> Result<OAuthTokenResponse, AuthError> {
        let callback = AuthorizationCallback::from_redirect_url(callback_url)?;
        self.handle_callback_with_issuer(
            &callback.code,
            &callback.csrf_token,
            callback.issuer.as_deref(),
        )
        .await
    }
}

/// http client extension, automatically add authorization header
pub struct AuthorizedHttpClient {
    auth_manager: Arc<AuthorizationManager>,
    inner_client: ReqwestClient,
}

impl AuthorizedHttpClient {
    /// create new authorized http client
    pub fn new(auth_manager: Arc<AuthorizationManager>, client: Option<ReqwestClient>) -> Self {
        let inner_client = client.unwrap_or_default();
        Self {
            auth_manager,
            inner_client,
        }
    }

    /// send authorized request
    pub async fn request<U: IntoUrl>(
        &self,
        method: reqwest::Method,
        url: U,
    ) -> Result<reqwest::RequestBuilder, AuthError> {
        let request = self.inner_client.request(method, url);
        self.auth_manager.prepare_request(request).await
    }

    /// send get request
    pub async fn get<U: IntoUrl>(&self, url: U) -> Result<reqwest::Response, AuthError> {
        let request = self.request(reqwest::Method::GET, url).await?;
        let response = request.send().await?;
        self.auth_manager.handle_response(response).await
    }

    /// send post request
    pub async fn post<U: IntoUrl>(&self, url: U) -> Result<reqwest::RequestBuilder, AuthError> {
        self.request(reqwest::Method::POST, url).await
    }
}

/// OAuth state machine
/// Use the OAuthState to manage the OAuth client is more recommend
/// But also you can use the AuthorizationManager,AuthorizationSession,AuthorizedHttpClient directly
#[non_exhaustive]
pub enum OAuthState {
    /// the AuthorizationManager
    Unauthorized(AuthorizationManager),
    /// the AuthorizationSession
    Session(AuthorizationSession),
    /// the authd AuthorizationManager
    Authorized(AuthorizationManager),
    /// the authd http client
    AuthorizedHttpClient(AuthorizedHttpClient),
}

impl OAuthState {
    fn oauth_http_client_config(&self) -> (Arc<dyn OAuthHttpClient>, OAuthHttpRedirectPolicy) {
        let manager = match self {
            OAuthState::Unauthorized(manager) | OAuthState::Authorized(manager) => manager,
            OAuthState::Session(session) => &session.auth_manager,
            OAuthState::AuthorizedHttpClient(client) => &client.auth_manager,
        };
        (
            Arc::clone(&manager.http_client),
            manager.refresh_redirect_policy,
        )
    }

    async fn placeholder_state(&self) -> Result<Self, AuthError> {
        let (http_client, refresh_redirect_policy) = self.oauth_http_client_config();
        Ok(OAuthState::Unauthorized(
            AuthorizationManager::new_inner(
                DEFAULT_EXCHANGE_URL,
                http_client,
                refresh_redirect_policy,
            )
            .await?,
        ))
    }

    /// Create new OAuth state machine
    pub async fn new<U: IntoUrl>(
        base_url: U,
        client: Option<ReqwestClient>,
    ) -> Result<Self, AuthError> {
        let mut manager = AuthorizationManager::new(base_url).await?;
        if let Some(client) = client {
            manager.with_client(client)?;
        }

        Ok(OAuthState::Unauthorized(manager))
    }

    /// Create an OAuth state machine that routes all OAuth HTTP operations
    /// through the supplied client.
    pub async fn new_with_oauth_http_client<U: IntoUrl>(
        base_url: U,
        client: Arc<dyn OAuthHttpClient>,
    ) -> Result<Self, AuthError> {
        let manager = AuthorizationManager::new_with_oauth_http_client(base_url, client).await?;
        Ok(OAuthState::Unauthorized(manager))
    }

    /// Get client_id and OAuth credentials
    pub async fn get_credentials(&self) -> Result<Credentials, AuthError> {
        // return client_id and credentials
        match self {
            OAuthState::Unauthorized(manager) | OAuthState::Authorized(manager) => {
                manager.get_credentials().await
            }
            OAuthState::Session(session) => session.get_credentials().await,
            OAuthState::AuthorizedHttpClient(client) => client.auth_manager.get_credentials().await,
        }
    }

    /// Set the issuer of the authorization server this client expects to use.
    ///
    /// [`Self::start_authorization`], [`Self::set_credentials`] and
    /// [`Self::authenticate_client_credentials`] then fail with
    /// [`AuthError::AuthorizationServerMismatch`] or
    /// [`AuthError::AuthorizationServerMissingIssuer`] unless the discovered
    /// authorization server metadata names this issuer, and the state stays
    /// `Unauthorized`. See [`AuthorizationManager::set_expected_issuer`] for
    /// how the issuer is compared.
    ///
    /// Call this once, right after creating the state machine. It returns an
    /// error outside the `Unauthorized` state and once metadata has been
    /// resolved. The value is kept when a later step fails or is cancelled, so
    /// a retry is compared with the same issuer.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use rmcp::transport::auth::{ClientCredentialsConfig, OAuthState};
    ///
    /// # async fn authenticate() -> Result<(), Box<dyn std::error::Error>> {
    /// let mut state = OAuthState::new("https://mcp.example.com/mcp", None).await?;
    /// state.set_expected_issuer("https://auth.example.com")?;
    ///
    /// // an error unless discovery leads to https://auth.example.com
    /// state
    ///     .authenticate_client_credentials(ClientCredentialsConfig::ClientSecret {
    ///         client_id: "my-client-id".to_string(),
    ///         client_secret: "my-client-secret".to_string(),
    ///         scopes: vec![],
    ///         resource: Some("https://mcp.example.com/mcp".to_string()),
    ///     })
    ///     .await?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn set_expected_issuer(&mut self, issuer: impl Into<String>) -> Result<(), AuthError> {
        let OAuthState::Unauthorized(manager) = self else {
            return Err(AuthError::InternalError(
                "Cannot set the expected issuer in this state".to_string(),
            ));
        };
        manager.set_expected_issuer(issuer)
    }

    /// Manually set credentials and move into authorized state
    /// Useful if you're caching credentials externally and wish to reuse them
    ///
    /// Metadata is read from the well-known locations first. The resource
    /// endpoint is asked for a challenge only when they publish nothing.
    pub async fn set_credentials(
        &mut self,
        client_id: &str,
        credentials: OAuthTokenResponse,
    ) -> Result<(), AuthError> {
        let OAuthState::Unauthorized(manager) = self else {
            return Err(AuthError::InternalError(
                "Cannot set credentials in this state".to_string(),
            ));
        };

        let granted_scopes: Vec<String> = credentials
            .scopes()
            .map(|scopes| scopes.iter().map(|s| s.to_string()).collect())
            .unwrap_or_default();

        let resolution = manager
            .resolve_metadata_with(None, ResourceProbe::LastResort)
            .await?;
        manager.metadata = Some(resolution.metadata);

        let stored = StoredCredentials {
            client_id: client_id.to_string(),
            token_response: Some(credentials),
            granted_scopes: granted_scopes.clone(),
            token_received_at: Some(AuthorizationManager::now_epoch_secs()),
            issuer: manager.metadata_server(),
        };
        manager.credential_store.save(stored).await?;

        manager.configure_client_id(client_id)?;
        *manager.current_scopes.write().await = granted_scopes;

        let placeholder = self.placeholder_state().await?;
        if let OAuthState::Unauthorized(manager) = std::mem::replace(self, placeholder) {
            *self = OAuthState::Authorized(manager);
        }
        Ok(())
    }

    /// Start authorization.
    ///
    /// Selects a client registration mechanism from the identity material in
    /// `request`, following the [MCP authorization specification](https://modelcontextprotocol.io/specification/2026-07-28/basic/authorization/client-registration)
    /// priority order:
    ///
    /// 1. Pre-registered client information
    ///    ([`AuthorizationRequest::with_preregistered_client`]), when available
    /// 2. Client ID Metadata Documents
    ///    ([`AuthorizationRequest::with_client_metadata_url`]), when the
    ///    authorization server advertises `client_id_metadata_document_supported`
    /// 3. Dynamic Client Registration, when the authorization server
    ///    advertises a `registration_endpoint`
    ///
    /// If `request.scopes` is empty, scopes are selected using the SDK's
    /// configured scope-selection policy.
    ///
    /// On failure or cancellation, the state stays `Unauthorized` so callers
    /// can retry without losing the original configuration and stores.
    pub async fn start_authorization(
        &mut self,
        request: AuthorizationRequest,
    ) -> Result<(), AuthError> {
        let OAuthState::Unauthorized(manager) = self else {
            return Err(AuthError::InternalError(
                "Already in session state".to_string(),
            ));
        };
        debug!("start discovery");
        let metadata = manager
            .resolve_metadata_from_challenge(request.challenge.as_deref())
            .await?
            .metadata;
        manager.metadata = Some(metadata);
        debug!("start session");
        let (auth_url, redirect_uri) = AuthorizationSession::prepare(manager, request).await?;

        let placeholder = self.placeholder_state().await?;
        if let OAuthState::Unauthorized(auth_manager) = std::mem::replace(self, placeholder) {
            *self = OAuthState::Session(AuthorizationSession {
                auth_manager,
                auth_url,
                redirect_uri,
            });
        }
        Ok(())
    }

    /// complete authorization
    pub async fn complete_authorization(&mut self) -> Result<(), AuthError> {
        if !matches!(self, OAuthState::Session(_)) {
            return Err(AuthError::InternalError("Not in session state".to_string()));
        }
        let placeholder = self.placeholder_state().await?;
        if let OAuthState::Session(session) = std::mem::replace(self, placeholder) {
            *self = OAuthState::Authorized(session.auth_manager);
        }
        Ok(())
    }
    /// convert to authorized http client
    pub async fn to_authorized_http_client(&mut self) -> Result<(), AuthError> {
        if !matches!(self, OAuthState::Authorized(_)) {
            return Err(AuthError::InternalError(
                "Not in authorized state".to_string(),
            ));
        }
        let placeholder = self.placeholder_state().await?;
        if let OAuthState::Authorized(manager) = std::mem::replace(self, placeholder) {
            *self = OAuthState::AuthorizedHttpClient(AuthorizedHttpClient::new(
                Arc::new(manager),
                None,
            ));
        }
        Ok(())
    }

    /// request scope upgrade (Authorized -> Session); returns auth URL to open
    pub async fn request_scope_upgrade(
        &mut self,
        required_scope: &str,
        redirect_uri: &str,
    ) -> Result<String, AuthError> {
        let OAuthState::Authorized(manager) = self else {
            return Err(AuthError::InternalError(
                "Not in authorized state".to_string(),
            ));
        };
        let auth_url = manager
            .request_scope_upgrade_with_redirect(required_scope, Some(redirect_uri))
            .await?;

        let placeholder = self.placeholder_state().await?;
        if let OAuthState::Authorized(manager) = std::mem::replace(self, placeholder) {
            *self = OAuthState::Session(AuthorizationSession::for_scope_upgrade(
                manager,
                auth_url.clone(),
                redirect_uri,
            ));
        }
        Ok(auth_url)
    }

    /// get current authorization url
    pub async fn get_authorization_url(&self) -> Result<String, AuthError> {
        match self {
            OAuthState::Session(session) => Ok(session.get_authorization_url().to_string()),
            OAuthState::Unauthorized(_) => {
                Err(AuthError::InternalError("Not in session state".to_string()))
            }
            OAuthState::Authorized(_) => {
                Err(AuthError::InternalError("Already authorized".to_string()))
            }
            OAuthState::AuthorizedHttpClient(_) => {
                Err(AuthError::InternalError("Already authorized".to_string()))
            }
        }
    }

    /// handle authorization callback without its `iss` parameter
    ///
    /// This fails with [`AuthError::AuthorizationServerMissingIssuer`] when the
    /// authorization server requires `iss`, so prefer
    /// [`Self::handle_callback_url`]. See
    /// [`AuthorizationManager::exchange_code_for_token_with_issuer`] for when
    /// the callback is refused.
    pub async fn handle_callback(&mut self, code: &str, csrf_token: &str) -> Result<(), AuthError> {
        self.handle_callback_with_issuer(code, csrf_token, None)
            .await
    }

    /// handle authorization callback, checking its RFC 9207 authorization
    /// response issuer (`iss`); pass `None` when the callback has none
    ///
    /// See [`AuthorizationManager::exchange_code_for_token_with_issuer`] for
    /// when the callback is refused, including when it has no `iss`.
    pub async fn handle_callback_with_issuer(
        &mut self,
        code: &str,
        csrf_token: &str,
        issuer: Option<&str>,
    ) -> Result<(), AuthError> {
        match self {
            OAuthState::Session(session) => {
                session
                    .handle_callback_with_issuer(code, csrf_token, issuer)
                    .await?;
                self.complete_authorization().await
            }
            OAuthState::Unauthorized(_) => {
                Err(AuthError::InternalError("Not in session state".to_string()))
            }
            OAuthState::Authorized(_) => {
                Err(AuthError::InternalError("Already authorized".to_string()))
            }
            OAuthState::AuthorizedHttpClient(_) => {
                Err(AuthError::InternalError("Already authorized".to_string()))
            }
        }
    }

    /// handle an OAuth redirect URL, reading its `code`, `state` and RFC 9207
    /// `iss` parameters
    ///
    /// See [`AuthorizationManager::exchange_code_for_token_with_issuer`] for
    /// when the callback is refused.
    pub async fn handle_callback_url(&mut self, callback_url: &str) -> Result<(), AuthError> {
        let callback = AuthorizationCallback::from_redirect_url(callback_url)?;
        self.handle_callback_with_issuer(
            &callback.code,
            &callback.csrf_token,
            callback.issuer.as_deref(),
        )
        .await
    }

    /// get access token
    pub async fn get_access_token(&self) -> Result<String, AuthError> {
        match self {
            OAuthState::Unauthorized(manager) => manager.get_access_token().await,
            OAuthState::Session(_) => {
                Err(AuthError::InternalError("Not in manager state".to_string()))
            }
            OAuthState::Authorized(_) => {
                Err(AuthError::InternalError("Already authorized".to_string()))
            }
            OAuthState::AuthorizedHttpClient(_) => {
                Err(AuthError::InternalError("Already authorized".to_string()))
            }
        }
    }

    /// refresh access token
    pub async fn refresh_token(&self) -> Result<(), AuthError> {
        match self {
            OAuthState::Unauthorized(_) => {
                Err(AuthError::InternalError("Not in manager state".to_string()))
            }
            OAuthState::Session(_) => {
                Err(AuthError::InternalError("Not in manager state".to_string()))
            }
            OAuthState::Authorized(manager) => {
                manager.refresh_token().await?;
                Ok(())
            }
            OAuthState::AuthorizedHttpClient(_) => {
                Err(AuthError::InternalError("Already authorized".to_string()))
            }
        }
    }

    pub fn into_authorization_manager(self) -> Option<AuthorizationManager> {
        match self {
            OAuthState::Authorized(manager) => Some(manager),
            _ => None,
        }
    }

    /// Authenticate using OAuth 2.0 Client Credentials flow (SEP-1046).
    ///
    /// Transitions directly from `Unauthorized` to `Authorized`, skipping the
    /// interactive `Session` state entirely. Discovers metadata, configures the
    /// client, and exchanges credentials for an access token.
    pub async fn authenticate_client_credentials(
        &mut self,
        config: ClientCredentialsConfig,
    ) -> Result<(), AuthError> {
        let OAuthState::Unauthorized(manager) = self else {
            return Err(AuthError::InternalError(
                "Client credentials flow requires Unauthorized state".to_string(),
            ));
        };

        // Discover metadata
        let resolution = manager.resolve_metadata().await?;
        manager.metadata = Some(resolution.metadata);

        // Validate server supports the requested auth method
        manager.validate_client_credentials_metadata(&config)?;

        // Configure OAuth client
        manager.configure_client_credentials(&config)?;

        // Exchange credentials for token
        manager.exchange_client_credentials(&config).await?;

        let placeholder = self.placeholder_state().await?;
        if let OAuthState::Unauthorized(manager) = std::mem::replace(self, placeholder) {
            *self = OAuthState::Authorized(manager);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::{HashMap, VecDeque},
        error::Error,
        sync::{Arc, Mutex as StdMutex},
    };

    use oauth2::{AuthType, CsrfToken, HttpResponse, PkceCodeVerifier, TokenResponse};
    use reqwest::StatusCode;
    use rstest::rstest;
    use tokio::sync::{Mutex, OwnedMutexGuard, Semaphore};
    use url::Url;

    use super::{
        AuthError, AuthorizationCallback, AuthorizationManager, AuthorizationMetadata,
        AuthorizationMetadataSource, AuthorizationRequest, AuthorizationSession,
        ClientRegistrationResponse, CredentialRefreshGuard, CredentialStore,
        DiscoveredProtectedResource, InMemoryCredentialStore, InMemoryStateStore,
        InitialScopeState, OAuthClientConfig, OAuthHttpClient, OAuthHttpClientError,
        OAuthHttpClientFuture, OAuthHttpRedirectPolicy, OAuthHttpRequest,
        ProtectedResourceMetadataInvalidReason, ResourceMetadataUrlOrigin, ScopeUpgradeConfig,
        StateStore, StoredAuthorizationState, is_client_id_metadata_url, is_https_url,
    };
    use crate::transport::auth::VendorExtraTokenFields;

    #[derive(Clone, Debug, PartialEq, Eq)]
    struct RecordedOAuthRequest {
        method: String,
        uri: String,
        redirect_policy: OAuthHttpRedirectPolicy,
        body: Vec<u8>,
    }

    #[derive(Clone, Default)]
    struct RecordingOAuthHttpClient {
        requests: Arc<StdMutex<Vec<RecordedOAuthRequest>>>,
        responses: Arc<StdMutex<VecDeque<HttpResponse>>>,
    }

    impl RecordingOAuthHttpClient {
        fn with_responses(responses: Vec<HttpResponse>) -> Self {
            Self {
                responses: Arc::new(StdMutex::new(responses.into())),
                ..Default::default()
            }
        }

        fn requests(&self) -> Vec<RecordedOAuthRequest> {
            self.requests.lock().unwrap().clone()
        }
    }

    impl OAuthHttpClient for RecordingOAuthHttpClient {
        fn execute(&self, request: OAuthHttpRequest) -> OAuthHttpClientFuture<'_> {
            self.requests.lock().unwrap().push(RecordedOAuthRequest {
                method: request.request.method().to_string(),
                uri: request.request.uri().to_string(),
                redirect_policy: request.redirect_policy,
                body: request.request.body().clone(),
            });
            let response = self.responses.lock().unwrap().pop_front();
            Box::pin(async move { response.ok_or_else(|| "missing fake response".into()) })
        }
    }

    fn http_response(status: u16, body: serde_json::Value) -> HttpResponse {
        oauth2::http::Response::builder()
            .status(status)
            .body(serde_json::to_vec(&body).unwrap())
            .unwrap()
    }

    fn challenge_response(challenge: &str) -> HttpResponse {
        oauth2::http::Response::builder()
            .status(401)
            .header("www-authenticate", challenge)
            .body(Vec::new())
            .unwrap()
    }

    fn redirect_response(location: &str) -> HttpResponse {
        oauth2::http::Response::builder()
            .status(302)
            .header("location", location)
            .body(Vec::new())
            .unwrap()
    }

    fn empty_response(status: u16) -> HttpResponse {
        oauth2::http::Response::builder()
            .status(status)
            .body(Vec::new())
            .unwrap()
    }

    #[test]
    fn oauth_http_client_error_preserves_source_chain() {
        #[derive(Debug, thiserror::Error)]
        #[error("request failed")]
        struct RequestError(#[source] std::io::Error);

        let error: OAuthHttpClientError = RequestError(std::io::Error::other(
            "certificate signed by unknown authority",
        ))
        .into();
        assert!(error.downcast_ref::<RequestError>().is_some());

        let url = Url::parse("https://mcp.example.com/mcp").unwrap();
        let error = AuthorizationManager::discovery_failed(&url, error);
        assert_eq!(
            error.to_string(),
            "OAuth metadata discovery failed for https://mcp.example.com/mcp"
        );
        assert!(matches!(
            &error,
            AuthError::DiscoveryRequestFailed { url: actual, .. } if actual == &url
        ));
        let source = error.source().expect("request error should be preserved");
        assert!(source.downcast_ref::<RequestError>().is_some());
        let nested_source = source.source().expect("nested source should be preserved");
        assert_eq!(
            nested_source.to_string(),
            "certificate signed by unknown authority"
        );
    }

    #[tokio::test]
    async fn default_oauth_http_client_honors_redirect_policy() {
        use axum::{Router, routing::post};

        let received = Arc::new(StdMutex::new(Vec::new()));
        let capture = Arc::clone(&received);
        let app = Router::new()
            .route(
                "/redirect",
                post(|| async { (StatusCode::TEMPORARY_REDIRECT, [("location", "/token")]) }),
            )
            .route(
                "/token",
                post(move |body: String| {
                    let capture = Arc::clone(&capture);
                    async move {
                        capture.lock().unwrap().push(body);
                        StatusCode::OK
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}/redirect", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = super::default_oauth_http_client().unwrap();

        for (policy, expected) in [
            (
                OAuthHttpRedirectPolicy::Stop,
                StatusCode::TEMPORARY_REDIRECT,
            ),
            (OAuthHttpRedirectPolicy::Follow, StatusCode::OK),
        ] {
            let request = oauth2::http::Request::builder()
                .method("POST")
                .uri(&endpoint)
                .body(b"credential-sentinel".to_vec())
                .unwrap();
            let response = client
                .execute(OAuthHttpRequest::new(request, policy))
                .await
                .unwrap();
            assert_eq!(response.status(), expected);
            let expected_bodies = if policy == OAuthHttpRedirectPolicy::Stop {
                vec![]
            } else {
                vec!["credential-sentinel".to_owned()]
            };
            assert_eq!(*received.lock().unwrap(), expected_bodies);
        }
    }

    #[tokio::test]
    async fn default_http_client_preserves_connection_failure_cause() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        drop(listener);

        let manager = AuthorizationManager::new(&url).await.unwrap();
        let error = manager.resolve_metadata().await.unwrap_err();

        assert!(
            matches!(
                &error,
                AuthError::DiscoveryRequestFailed { url: failed_url, .. }
                    if failed_url.as_str() == url
            ),
            "unexpected discovery error: {error}"
        );
        let mut sources = Vec::new();
        let mut refused = false;
        let mut source = error.source();
        while let Some(cause) = source {
            refused |= cause
                .downcast_ref::<std::io::Error>()
                .is_some_and(|io| io.kind() == std::io::ErrorKind::ConnectionRefused);
            sources.push(cause.to_string());
            source = cause.source();
        }
        assert!(
            refused,
            "connection failure source should remain available: {sources:?}"
        );
    }

    #[tokio::test]
    async fn authorization_metadata_propagates_transport_failure() {
        let responses = preregistered_discovery_responses()
            .into_iter()
            .take(2)
            .collect();
        let client = RecordingOAuthHttpClient::with_responses(responses);
        let manager = AuthorizationManager::new_with_oauth_http_client(
            "https://mcp.example.com/mcp",
            Arc::new(client.clone()),
        )
        .await
        .unwrap();

        let error = manager.resolve_metadata().await.unwrap_err();

        assert!(
            matches!(
                &error,
                AuthError::DiscoveryRequestFailed { url, .. }
                    if url.as_str() == "https://auth.example.com/.well-known/oauth-authorization-server"
            ),
            "unexpected discovery error: {error}"
        );
        assert!(
            error
                .source()
                .is_some_and(|source| source.to_string().contains("missing fake response"))
        );
        assert_eq!(client.requests().len(), 3);
    }

    #[tokio::test]
    async fn discovery_propagates_server_errors() {
        let manager = AuthorizationManager::new_with_oauth_http_client(
            "https://mcp.example.com/mcp",
            Arc::new(RecordingOAuthHttpClient::with_responses(vec![
                empty_response(503),
            ])),
        )
        .await
        .unwrap();

        let error = manager.resolve_metadata().await.unwrap_err();

        assert!(
            matches!(
                &error,
                AuthError::DiscoveryRequestFailed { url, .. }
                    if url.as_str() == "https://mcp.example.com/mcp"
            ),
            "unexpected discovery error: {error}"
        );
        assert!(
            error
                .source()
                .is_some_and(|source| source.to_string().contains("503"))
        );
    }

    #[rstest]
    #[case::resource_request_timeout(StatusCode::REQUEST_TIMEOUT, 0, "https://mcp.example.com/mcp")]
    #[case::resource_too_early(StatusCode::TOO_EARLY, 0, "https://mcp.example.com/mcp")]
    #[case::resource_too_many_requests(
        StatusCode::TOO_MANY_REQUESTS,
        0,
        "https://mcp.example.com/mcp"
    )]
    #[case::protected_metadata_request_timeout(
        StatusCode::REQUEST_TIMEOUT,
        1,
        "https://mcp.example.com/.well-known/oauth-protected-resource"
    )]
    #[case::protected_metadata_too_early(
        StatusCode::TOO_EARLY,
        1,
        "https://mcp.example.com/.well-known/oauth-protected-resource"
    )]
    #[case::protected_metadata_too_many_requests(
        StatusCode::TOO_MANY_REQUESTS,
        1,
        "https://mcp.example.com/.well-known/oauth-protected-resource"
    )]
    #[case::authorization_request_timeout(
        StatusCode::REQUEST_TIMEOUT,
        2,
        "https://auth.example.com/.well-known/oauth-authorization-server"
    )]
    #[case::authorization_too_early(
        StatusCode::TOO_EARLY,
        2,
        "https://auth.example.com/.well-known/oauth-authorization-server"
    )]
    #[case::authorization_too_many_requests(
        StatusCode::TOO_MANY_REQUESTS,
        2,
        "https://auth.example.com/.well-known/oauth-authorization-server"
    )]
    #[tokio::test]
    async fn discovery_propagates_transient_client_errors(
        #[case] status: StatusCode,
        #[case] successful_response_count: usize,
        #[case] expected_url: &str,
    ) {
        let mut responses = preregistered_discovery_responses();
        responses.insert(successful_response_count, empty_response(status.as_u16()));

        let client = RecordingOAuthHttpClient::with_responses(responses);
        let manager = AuthorizationManager::new_with_oauth_http_client(
            "https://mcp.example.com/mcp",
            Arc::new(client.clone()),
        )
        .await
        .unwrap();

        let error = manager.resolve_metadata().await.unwrap_err();

        assert!(
            matches!(
                &error,
                AuthError::DiscoveryRequestFailed { url, .. }
                    if url.as_str() == expected_url
            ),
            "unexpected discovery error for {status}: {error}"
        );
        assert!(
            error
                .source()
                .is_some_and(|source| source.to_string().contains(status.as_str()))
        );
        assert_eq!(client.requests().len(), successful_response_count + 1);
    }

    #[tokio::test]
    async fn custom_http_client_handles_protected_resource_discovery() {
        let challenge = oauth2::http::Response::builder()
            .status(401)
            .header(
                "www-authenticate",
                r#"Bearer resource_metadata="https://mcp.example.com/.well-known/oauth-protected-resource""#,
            )
            .body(Vec::new())
            .unwrap();
        let client = RecordingOAuthHttpClient::with_responses(vec![
            challenge,
            http_response(
                200,
                serde_json::json!({
                    "resource": "https://mcp.example.com",
                    "authorization_servers": ["https://auth.example.com"]
                }),
            ),
            http_response(
                200,
                serde_json::json!({
                    "issuer": "https://auth.example.com",
                    "authorization_endpoint": "https://auth.example.com/authorize",
                    "token_endpoint": "https://auth.example.com/token"
                }),
            ),
        ]);
        let manager = AuthorizationManager::new_with_oauth_http_client(
            "https://mcp.example.com/mcp",
            Arc::new(client.clone()),
        )
        .await
        .unwrap();

        let metadata = manager.resolve_metadata().await.unwrap().metadata;

        assert_eq!(metadata.token_endpoint, "https://auth.example.com/token");
        assert_eq!(
            manager.discovered_resource.read().await.as_deref(),
            Some("https://mcp.example.com")
        );
        assert_eq!(
            client.requests(),
            vec![
                RecordedOAuthRequest {
                    method: "GET".to_string(),
                    uri: "https://mcp.example.com/mcp".to_string(),
                    redirect_policy: OAuthHttpRedirectPolicy::Stop,
                    body: Vec::new(),
                },
                RecordedOAuthRequest {
                    method: "GET".to_string(),
                    uri: "https://mcp.example.com/.well-known/oauth-protected-resource".to_string(),
                    redirect_policy: OAuthHttpRedirectPolicy::Stop,
                    body: Vec::new(),
                },
                RecordedOAuthRequest {
                    method: "GET".to_string(),
                    uri: "https://auth.example.com/.well-known/oauth-authorization-server"
                        .to_string(),
                    redirect_policy: OAuthHttpRedirectPolicy::Stop,
                    body: Vec::new(),
                },
            ]
        );
    }

    #[tokio::test]
    async fn refresh_token_uses_discovered_protected_resource() {
        let challenge = oauth2::http::Response::builder()
            .status(401)
            .header(
                "www-authenticate",
                r#"Bearer resource_metadata="https://mcp.example.com/.well-known/oauth-protected-resource""#,
            )
            .body(Vec::new())
            .unwrap();
        let client = RecordingOAuthHttpClient::with_responses(vec![
            challenge,
            http_response(
                200,
                serde_json::json!({
                    "resource": "https://mcp.example.com",
                    "authorization_servers": ["https://auth.example.com"]
                }),
            ),
            http_response(
                200,
                serde_json::json!({
                    "issuer": "https://auth.example.com",
                    "authorization_endpoint": "https://auth.example.com/authorize",
                    "token_endpoint": "https://auth.example.com/token",
                    "response_types_supported": ["code"],
                    "code_challenge_methods_supported": ["S256"]
                }),
            ),
            http_response(
                200,
                serde_json::json!({
                    "access_token": "initial-access-token",
                    "token_type": "bearer",
                    "refresh_token": "initial-refresh-token",
                    "expires_in": 3600
                }),
            ),
            http_response(
                200,
                serde_json::json!({
                    "access_token": "refreshed-access-token",
                    "token_type": "bearer",
                    "refresh_token": "refreshed-refresh-token",
                    "expires_in": 3600
                }),
            ),
        ]);
        let mut manager = AuthorizationManager::new_with_oauth_http_client(
            "https://mcp.example.com/mcp",
            Arc::new(client.clone()),
        )
        .await
        .unwrap();

        let resolution = manager.resolve_metadata().await.unwrap();
        manager.set_metadata(resolution.metadata);
        manager.configure_client_id("test-client-id").unwrap();

        let authorization_url = manager.get_authorization_url(&[]).await.unwrap();
        let authorization_params: HashMap<String, String> = Url::parse(&authorization_url)
            .unwrap()
            .query_pairs()
            .into_owned()
            .collect();
        let state = authorization_params.get("state").unwrap();

        manager
            .exchange_code_for_token("authorization-code", state)
            .await
            .unwrap();
        manager.refresh_token().await.unwrap();

        let token_requests: Vec<HashMap<String, String>> = client
            .requests()
            .into_iter()
            .filter(|request| request.uri == "https://auth.example.com/token")
            .map(|request| {
                url::form_urlencoded::parse(&request.body)
                    .into_owned()
                    .collect()
            })
            .collect();

        assert_eq!(token_requests.len(), 2);
        assert_eq!(
            token_requests[0].get("grant_type").map(String::as_str),
            Some("authorization_code")
        );
        assert_eq!(
            token_requests[1].get("grant_type").map(String::as_str),
            Some("refresh_token")
        );
        assert_eq!(
            [
                authorization_params.get("resource").map(String::as_str),
                token_requests[0].get("resource").map(String::as_str),
                token_requests[1].get("resource").map(String::as_str),
            ],
            [Some("https://mcp.example.com"); 3],
            "authorization, code exchange, and refresh must use the discovered resource audience"
        );
    }

    #[tokio::test]
    async fn protected_resource_metadata_supports_authorization_server_path_insertion() {
        let client = RecordingOAuthHttpClient::with_responses(vec![
            empty_response(401),
            http_response(
                200,
                serde_json::json!({
                    "resource": "https://mcp.example.com/",
                    "authorization_servers": ["https://auth.example.com/tenant1"]
                }),
            ),
            http_response(
                200,
                serde_json::json!({
                    "issuer": "https://auth.example.com/tenant1",
                    "authorization_endpoint": "https://auth.example.com/tenant1/authorize",
                    "token_endpoint": "https://auth.example.com/tenant1/token"
                }),
            ),
        ]);
        let manager = AuthorizationManager::new_with_oauth_http_client(
            "https://mcp.example.com/",
            Arc::new(client.clone()),
        )
        .await
        .unwrap();

        let metadata = manager.resolve_metadata().await.unwrap().metadata;

        assert_eq!(
            (
                metadata.issuer.as_deref(),
                metadata.authorization_endpoint.as_str(),
                client
                    .requests()
                    .iter()
                    .map(|request| request.uri.as_str())
                    .collect::<Vec<_>>(),
            ),
            (
                Some("https://auth.example.com/tenant1"),
                "https://auth.example.com/tenant1/authorize",
                vec![
                    "https://mcp.example.com/",
                    "https://mcp.example.com/.well-known/oauth-protected-resource",
                    "https://auth.example.com/.well-known/oauth-authorization-server/tenant1",
                ],
            )
        );
    }

    #[tokio::test]
    async fn protected_resource_metadata_preserves_non_root_issuer_trailing_slash() {
        let client = RecordingOAuthHttpClient::with_responses(vec![
            empty_response(401),
            http_response(
                200,
                serde_json::json!({
                    "resource": "https://mcp.example.com/",
                    "authorization_servers": ["https://auth.example.com/tenant1/"]
                }),
            ),
            http_response(
                200,
                serde_json::json!({
                    "issuer": "https://auth.example.com/tenant1/",
                    "authorization_endpoint": "https://auth.example.com/tenant1/authorize",
                    "token_endpoint": "https://auth.example.com/tenant1/token"
                }),
            ),
        ]);
        let manager = AuthorizationManager::new_with_oauth_http_client(
            "https://mcp.example.com/",
            Arc::new(client.clone()),
        )
        .await
        .unwrap();

        let metadata = manager.resolve_metadata().await.unwrap().metadata;

        assert_eq!(
            (
                metadata.issuer.as_deref(),
                client.requests().last().map(|request| request.uri.as_str()),
            ),
            (
                Some("https://auth.example.com/tenant1/"),
                Some("https://auth.example.com/.well-known/oauth-authorization-server/tenant1"),
            )
        );
    }

    #[tokio::test]
    async fn protected_resource_metadata_preserves_explicit_default_port_in_issuer() {
        let client = RecordingOAuthHttpClient::with_responses(vec![
            empty_response(401),
            http_response(
                200,
                serde_json::json!({
                    "resource": "https://mcp.example.com/",
                    "authorization_servers": ["https://auth.example.com:443/tenant1"]
                }),
            ),
            http_response(
                200,
                serde_json::json!({
                    "issuer": "https://auth.example.com:443/tenant1",
                    "authorization_endpoint": "https://auth.example.com/tenant1/authorize",
                    "token_endpoint": "https://auth.example.com/tenant1/token"
                }),
            ),
        ]);
        let manager = AuthorizationManager::new_with_oauth_http_client(
            "https://mcp.example.com/",
            Arc::new(client.clone()),
        )
        .await
        .unwrap();

        let metadata = manager.resolve_metadata().await.unwrap().metadata;

        assert_eq!(
            (
                metadata.issuer.as_deref(),
                client.requests().last().map(|request| request.uri.as_str()),
            ),
            (
                Some("https://auth.example.com:443/tenant1"),
                Some("https://auth.example.com/.well-known/oauth-authorization-server/tenant1"),
            )
        );
    }

    #[tokio::test]
    async fn protected_resource_metadata_rejects_issuer_that_only_drops_advertised_port() {
        let client = RecordingOAuthHttpClient::with_responses(vec![
            empty_response(401),
            http_response(
                200,
                serde_json::json!({
                    "resource": "https://mcp.example.com/",
                    "authorization_servers": ["https://auth.example.com:443/tenant1"]
                }),
            ),
            http_response(
                200,
                serde_json::json!({
                    "issuer": "https://auth.example.com/tenant1",
                    "authorization_endpoint": "https://auth.example.com/tenant1/authorize",
                    "token_endpoint": "https://auth.example.com/tenant1/token"
                }),
            ),
        ]);
        let manager = AuthorizationManager::new_with_oauth_http_client(
            "https://mcp.example.com/",
            Arc::new(client.clone()),
        )
        .await
        .unwrap();

        assert!(manager.resolve_metadata().await.is_err());
    }

    #[tokio::test]
    async fn protected_resource_metadata_preserves_explicit_default_port_in_well_known_url() {
        let client = RecordingOAuthHttpClient::with_responses(vec![
            empty_response(401),
            http_response(
                200,
                serde_json::json!({
                    "resource": "https://mcp.example.com/",
                    "authorization_servers": [
                        "https://auth.example.com:443/.well-known/oauth-authorization-server/tenant1"
                    ]
                }),
            ),
            http_response(
                200,
                serde_json::json!({
                    "issuer": "https://auth.example.com:443/tenant1",
                    "authorization_endpoint": "https://auth.example.com/tenant1/authorize",
                    "token_endpoint": "https://auth.example.com/tenant1/token"
                }),
            ),
        ]);
        let manager = AuthorizationManager::new_with_oauth_http_client(
            "https://mcp.example.com/",
            Arc::new(client.clone()),
        )
        .await
        .unwrap();

        let metadata = manager.resolve_metadata().await.unwrap().metadata;

        assert_eq!(
            metadata.issuer.as_deref(),
            Some("https://auth.example.com:443/tenant1")
        );
    }

    #[tokio::test]
    async fn authorization_metadata_rejects_mismatched_issuer() {
        let client = RecordingOAuthHttpClient::with_responses(vec![
            empty_response(401),
            http_response(
                200,
                serde_json::json!({
                    "resource": "https://mcp.example.com/",
                    "authorization_servers": ["https://auth.example.com/tenant1"]
                }),
            ),
            http_response(
                200,
                serde_json::json!({
                    "resource": "https://mcp.example.com/",
                    "authorization_servers": ["https://auth.example.com/tenant1"]
                }),
            ),
            http_response(
                200,
                serde_json::json!({
                    "issuer": "https://evil.example.com/tenant1",
                    "authorization_endpoint": "https://evil.example.com/tenant1/authorize",
                    "token_endpoint": "https://evil.example.com/tenant1/token"
                }),
            ),
        ]);
        let manager = AuthorizationManager::new_with_oauth_http_client(
            "https://mcp.example.com/",
            Arc::new(client),
        )
        .await
        .unwrap();

        let error = manager.resolve_metadata().await.unwrap_err();

        assert!(
            matches!(
                error,
                AuthError::AuthorizationServerMismatch {
                    ref expected_issuer,
                    ref received_issuer
                } if expected_issuer == "https://auth.example.com/tenant1"
                    && received_issuer == "https://evil.example.com/tenant1"
            ),
            "expected authorization server issuer mismatch, got: {error:?}"
        );
    }

    #[rstest]
    #[case::oidc_path_appended(
        "https://auth.example.com/tenant1/.well-known/openid-configuration",
        "https://auth.example.com/tenant1"
    )]
    #[case::oidc_path_appended_trailing_slash(
        "https://auth.example.com/tenant1/.well-known/openid-configuration/",
        "https://auth.example.com/tenant1"
    )]
    #[case::oauth_path_appended(
        "https://example.okta.com/oauth2/default/.well-known/oauth-authorization-server",
        "https://example.okta.com/oauth2/default"
    )]
    #[case::oidc_path_inserted(
        "https://auth.example.com/.well-known/openid-configuration/tenant1",
        "https://auth.example.com/tenant1"
    )]
    fn expected_issuer_is_derived_from_metadata_url(
        #[case] discovery_url: &str,
        #[case] expected_issuer: &str,
    ) {
        let discovery_url = Url::parse(discovery_url).unwrap();

        assert_eq!(
            AuthorizationManager::expected_issuer_for_authorization_metadata_url(&discovery_url)
                .as_deref(),
            Some(expected_issuer)
        );
    }

    #[rstest]
    #[case::extra_suffix("https://auth.example.com/.well-known/oauth-authorization-server.json")]
    #[case::unrelated_document("https://auth.example.com/.well-known/jwks.json")]
    fn expected_issuer_is_not_derived_from_unrecognized_well_known_url(
        #[case] discovery_url: &str,
    ) {
        let discovery_url = Url::parse(discovery_url).unwrap();

        assert_eq!(
            AuthorizationManager::expected_issuer_for_authorization_metadata_url(&discovery_url),
            None
        );
    }

    #[rstest]
    #[case::extra_suffix("https://auth.example.com/.well-known/oauth-authorization-server.json")]
    #[case::unrelated_document("https://auth.example.com/.well-known/jwks.json")]
    #[tokio::test]
    async fn authorization_metadata_skips_well_known_url_without_derivable_issuer(
        #[case] unrecognized_url: &str,
    ) {
        let client = RecordingOAuthHttpClient::with_responses(vec![
            empty_response(401),
            http_response(
                200,
                serde_json::json!({
                    "resource": "https://mcp.example.com/",
                    "authorization_servers": [unrecognized_url, "https://good.example.com"]
                }),
            ),
            http_response(
                200,
                serde_json::json!({
                    "issuer": "https://good.example.com",
                    "authorization_endpoint": "https://good.example.com/authorize",
                    "token_endpoint": "https://good.example.com/token"
                }),
            ),
        ]);
        let recorder = client.clone();
        let manager = AuthorizationManager::new_with_oauth_http_client(
            "https://mcp.example.com/",
            Arc::new(client),
        )
        .await
        .unwrap();

        let metadata = manager.resolve_metadata().await.unwrap().metadata;

        assert_eq!(metadata.issuer.as_deref(), Some("https://good.example.com"));
        assert!(
            recorder
                .requests()
                .iter()
                .all(|request| request.uri != unrecognized_url),
            "fetched metadata from a URL with no derivable issuer"
        );
    }

    #[test]
    fn authorization_metadata_allows_only_root_trailing_slash_equivalence() {
        assert!(AuthorizationManager::issuer_identifiers_match(
            "https://auth.example.com/",
            "https://auth.example.com"
        ));
        assert!(!AuthorizationManager::issuer_identifiers_match(
            "https://auth.example.com/tenant1/",
            "https://auth.example.com/tenant1"
        ));
    }

    #[tokio::test]
    async fn authorization_metadata_allows_missing_issuer_when_configured() {
        let metadata = AuthorizationMetadata {
            issuer: None,
            authorization_endpoint: "https://auth.example.com/tenant1/authorize".to_string(),
            token_endpoint: "https://auth.example.com/tenant1/token".to_string(),
            ..Default::default()
        };

        let mut manager = AuthorizationManager::new("https://mcp.example.com/")
            .await
            .unwrap();
        manager.set_allow_missing_issuer(true);

        manager
            .validate_authorization_metadata_issuer("https://auth.example.com/tenant1", &metadata)
            .unwrap();
    }

    #[tokio::test]
    async fn authorization_metadata_rejects_missing_issuer_by_default() {
        let metadata = AuthorizationMetadata {
            issuer: None,
            authorization_endpoint: "https://auth.example.com/tenant1/authorize".to_string(),
            token_endpoint: "https://auth.example.com/tenant1/token".to_string(),
            ..Default::default()
        };
        let manager = AuthorizationManager::new("https://mcp.example.com/")
            .await
            .unwrap();

        let error = manager
            .validate_authorization_metadata_issuer("https://auth.example.com/tenant1", &metadata)
            .unwrap_err();

        assert!(
            matches!(
                error,
                AuthError::AuthorizationServerMissingIssuer { ref expected_issuer }
                    if expected_issuer == "https://auth.example.com/tenant1"
            ),
            "expected missing issuer error, got: {error:?}"
        );
    }

    #[tokio::test]
    async fn protected_resource_metadata_supports_custom_location_and_oidc_path_append() {
        let challenge = oauth2::http::Response::builder()
            .status(401)
            .header(
                "www-authenticate",
                r#"Bearer resource_metadata="/custom/metadata/location.json""#,
            )
            .body(Vec::new())
            .unwrap();
        let client = RecordingOAuthHttpClient::with_responses(vec![
            challenge,
            http_response(
                200,
                serde_json::json!({
                    "resource": "https://mcp.example.com/mcp",
                    "authorization_servers": ["https://auth.example.com/tenant1"]
                }),
            ),
            empty_response(404),
            empty_response(404),
            http_response(
                200,
                serde_json::json!({
                    "issuer": "https://auth.example.com/tenant1",
                    "authorization_endpoint": "https://auth.example.com/tenant1/authorize",
                    "token_endpoint": "https://auth.example.com/tenant1/token"
                }),
            ),
        ]);
        let manager = AuthorizationManager::new_with_oauth_http_client(
            "https://mcp.example.com/mcp",
            Arc::new(client.clone()),
        )
        .await
        .unwrap();

        let metadata = manager.resolve_metadata().await.unwrap().metadata;

        assert_eq!(
            (
                metadata.token_endpoint.as_str(),
                client
                    .requests()
                    .iter()
                    .map(|request| request.uri.as_str())
                    .collect::<Vec<_>>(),
            ),
            (
                "https://auth.example.com/tenant1/token",
                vec![
                    "https://mcp.example.com/mcp",
                    "https://mcp.example.com/custom/metadata/location.json",
                    "https://auth.example.com/.well-known/oauth-authorization-server/tenant1",
                    "https://auth.example.com/.well-known/openid-configuration/tenant1",
                    "https://auth.example.com/tenant1/.well-known/openid-configuration",
                ],
            )
        );
        assert!(
            client
                .requests()
                .iter()
                .all(|request| request.method == "GET"),
            "discovery must not send non-GET requests"
        );
    }

    #[rstest]
    #[case::not_found(StatusCode::NOT_FOUND)]
    #[case::method_not_allowed(StatusCode::METHOD_NOT_ALLOWED)]
    #[tokio::test]
    async fn resolve_metadata_reports_legacy_fallback_when_nothing_is_discovered(
        #[case] status: StatusCode,
    ) {
        let client = RecordingOAuthHttpClient::with_responses(vec![
            empty_response(status.as_u16()),
            empty_response(status.as_u16()),
            empty_response(status.as_u16()),
            empty_response(status.as_u16()),
        ]);
        let manager = AuthorizationManager::new_with_oauth_http_client(
            "https://legacy.example.com/",
            Arc::new(client.clone()),
        )
        .await
        .unwrap();

        let resolution = manager.resolve_metadata().await.unwrap();

        assert_eq!(
            (
                resolution.source,
                resolution.metadata.authorization_endpoint.as_str(),
                resolution.metadata.token_endpoint.as_str(),
                resolution.metadata.registration_endpoint.as_deref(),
                client
                    .requests()
                    .iter()
                    .map(|request| request.uri.as_str())
                    .collect::<Vec<_>>(),
            ),
            (
                AuthorizationMetadataSource::LegacyEndpointFallback,
                "https://legacy.example.com/authorize",
                "https://legacy.example.com/token",
                Some("https://legacy.example.com/register"),
                vec![
                    "https://legacy.example.com/",
                    "https://legacy.example.com/.well-known/oauth-protected-resource",
                    "https://legacy.example.com/.well-known/oauth-authorization-server",
                    "https://legacy.example.com/.well-known/openid-configuration",
                ],
            )
        );
    }

    #[tokio::test]
    async fn resolve_metadata_reports_protected_resource_metadata() {
        let challenge = oauth2::http::Response::builder()
            .status(401)
            .header(
                "www-authenticate",
                r#"Bearer resource_metadata="https://mcp.example.com/.well-known/oauth-protected-resource""#,
            )
            .body(Vec::new())
            .unwrap();
        let client = RecordingOAuthHttpClient::with_responses(vec![
            challenge,
            http_response(
                200,
                serde_json::json!({
                    "resource": "https://mcp.example.com/mcp",
                    "authorization_servers": ["https://auth.example.com"]
                }),
            ),
            http_response(
                200,
                serde_json::json!({
                    "issuer": "https://auth.example.com",
                    "authorization_endpoint": "https://auth.example.com/authorize",
                    "token_endpoint": "https://auth.example.com/token"
                }),
            ),
        ]);
        let manager = AuthorizationManager::new_with_oauth_http_client(
            "https://mcp.example.com/mcp",
            Arc::new(client),
        )
        .await
        .unwrap();

        let resolution = manager.resolve_metadata().await.unwrap();

        assert_eq!(
            (
                resolution.source,
                resolution.metadata.token_endpoint.as_str(),
            ),
            (
                AuthorizationMetadataSource::ProtectedResourceMetadata,
                "https://auth.example.com/token",
            )
        );
    }

    #[tokio::test]
    async fn resolve_metadata_from_challenge_uses_challenge_pointer_and_scope() {
        let client = RecordingOAuthHttpClient::with_responses(vec![
            http_response(
                200,
                serde_json::json!({
                    "resource": "https://mcp.example.com/mcp",
                    "authorization_servers": ["https://auth.example.com"]
                }),
            ),
            http_response(
                200,
                serde_json::json!({
                    "issuer": "https://auth.example.com",
                    "authorization_endpoint": "https://auth.example.com/authorize",
                    "token_endpoint": "https://auth.example.com/token"
                }),
            ),
        ]);
        let manager = AuthorizationManager::new_with_oauth_http_client(
            "https://mcp.example.com/mcp",
            Arc::new(client.clone()),
        )
        .await
        .unwrap();

        let resolution = manager
            .resolve_metadata_from_challenge(Some(
                r#"Bearer resource_metadata="https://mcp.example.com/custom/prm.json", scope="mcp:read mcp:write""#,
            ))
            .await
            .unwrap();

        assert_eq!(
            (
                resolution.source,
                resolution.metadata.token_endpoint.as_str(),
                manager.select_scopes(None, &[]),
                client.requests().first().map(|request| request.uri.clone()),
            ),
            (
                AuthorizationMetadataSource::ProtectedResourceMetadata,
                "https://auth.example.com/token",
                vec!["mcp:read".to_string(), "mcp:write".to_string()],
                // discovery starts at the challenge's pointer: no probing
                Some("https://mcp.example.com/custom/prm.json".to_string()),
            )
        );
    }

    fn authorization_server_metadata(issuer: &str) -> HttpResponse {
        http_response(
            200,
            serde_json::json!({
                "issuer": issuer,
                "authorization_endpoint": format!("{issuer}/authorize"),
                "token_endpoint": format!("{issuer}/token")
            }),
        )
    }

    #[tokio::test]
    async fn resolve_metadata_reports_the_protected_resource_it_read() {
        let client = RecordingOAuthHttpClient::with_responses(vec![
            challenge_response(
                r#"Bearer resource_metadata="https://mcp.example.com/.well-known/oauth-protected-resource/mcp""#,
            ),
            http_response(
                200,
                serde_json::json!({
                    "resource": "https://mcp.example.com/mcp",
                    "authorization_servers": ["https://auth.example.com"],
                    "scopes_supported": ["mcp:read", "mcp:write"]
                }),
            ),
            authorization_server_metadata("https://auth.example.com"),
        ]);
        let manager = AuthorizationManager::new_with_oauth_http_client(
            "https://mcp.example.com/mcp/v1",
            Arc::new(client),
        )
        .await
        .unwrap();

        let resolution = manager.resolve_metadata().await.unwrap();

        assert_eq!(
            resolution.protected_resource,
            Some(DiscoveredProtectedResource {
                resource: "https://mcp.example.com/mcp".to_string(),
                scopes_supported: Some(vec!["mcp:read".to_string(), "mcp:write".to_string()]),
                authorization_server: Some("https://auth.example.com".to_string()),
            })
        );
    }

    #[tokio::test]
    async fn resolve_metadata_from_challenge_reports_the_protected_resource_it_read() {
        let client = RecordingOAuthHttpClient::with_responses(vec![
            http_response(
                200,
                serde_json::json!({
                    "resource": "https://mcp.example.com/mcp",
                    "authorization_servers": ["https://auth.example.com"]
                }),
            ),
            authorization_server_metadata("https://auth.example.com"),
        ]);
        let manager = AuthorizationManager::new_with_oauth_http_client(
            "https://mcp.example.com/mcp",
            Arc::new(client),
        )
        .await
        .unwrap();

        let resolution = manager
            .resolve_metadata_from_challenge(Some(
                r#"Bearer resource_metadata="https://mcp.example.com/custom/prm.json", scope="mcp:read""#,
            ))
            .await
            .unwrap();

        assert_eq!(
            resolution.protected_resource,
            Some(DiscoveredProtectedResource {
                resource: "https://mcp.example.com/mcp".to_string(),
                // the challenge's scope is not the document's
                scopes_supported: None,
                authorization_server: Some("https://auth.example.com".to_string()),
            })
        );
    }

    #[tokio::test]
    async fn resolve_metadata_reports_the_authorization_server_that_answered() {
        let client = RecordingOAuthHttpClient::with_responses(vec![
            challenge_response(
                r#"Bearer resource_metadata="https://mcp.example.com/.well-known/oauth-protected-resource/mcp""#,
            ),
            http_response(
                200,
                serde_json::json!({
                    "resource": "https://mcp.example.com/mcp",
                    "authorization_servers": [
                        "https://down.example.com",
                        "https://auth.example.com"
                    ]
                }),
            ),
            // neither well-known form of the first server answers
            empty_response(404),
            empty_response(404),
            authorization_server_metadata("https://auth.example.com"),
        ]);
        let manager = AuthorizationManager::new_with_oauth_http_client(
            "https://mcp.example.com/mcp",
            Arc::new(client),
        )
        .await
        .unwrap();

        let resolution = manager.resolve_metadata().await.unwrap();

        assert_eq!(
            resolution
                .protected_resource
                .and_then(|resource| resource.authorization_server),
            Some("https://auth.example.com".to_string())
        );
    }

    #[tokio::test]
    async fn resolve_metadata_reports_a_protected_resource_that_names_no_authorization_server() {
        let mut responses = vec![
            http_response(
                200,
                serde_json::json!({"status": "healthy", "message": "MCP server is running"}),
            ),
            http_response(
                200,
                serde_json::json!({"resource": "https://mcp.example.com/"}),
            ),
        ];
        responses.extend(std::iter::repeat_with(|| empty_response(404)).take(10));
        let manager = AuthorizationManager::new_with_oauth_http_client(
            "https://mcp.example.com/",
            Arc::new(RecordingOAuthHttpClient::with_responses(responses)),
        )
        .await
        .unwrap();

        let resolution = manager.resolve_metadata().await.unwrap();

        assert_eq!(
            resolution.protected_resource,
            Some(DiscoveredProtectedResource {
                resource: "https://mcp.example.com/".to_string(),
                scopes_supported: None,
                authorization_server: None,
            })
        );
    }

    #[tokio::test]
    async fn resolve_metadata_reports_no_protected_resource_for_authorization_server_metadata() {
        let client = RecordingOAuthHttpClient::with_responses(vec![
            empty_response(404),
            empty_response(404),
            empty_response(404),
            authorization_server_metadata("https://mcp.example.com"),
        ]);
        let manager = AuthorizationManager::new_with_oauth_http_client(
            "https://mcp.example.com/",
            Arc::new(client),
        )
        .await
        .unwrap();

        let resolution = manager.resolve_metadata().await.unwrap();

        assert_eq!(
            (resolution.source, resolution.protected_resource),
            (
                AuthorizationMetadataSource::AuthorizationServerMetadata,
                None
            )
        );
    }

    #[tokio::test]
    async fn resolve_metadata_reports_no_protected_resource_for_the_legacy_fallback() {
        let responses = std::iter::repeat_with(|| empty_response(404))
            .take(4)
            .collect();
        let manager = AuthorizationManager::new_with_oauth_http_client(
            "https://legacy.example.com/",
            Arc::new(RecordingOAuthHttpClient::with_responses(responses)),
        )
        .await
        .unwrap();

        let resolution = manager.resolve_metadata().await.unwrap();

        assert_eq!(
            (resolution.source, resolution.protected_resource),
            (AuthorizationMetadataSource::LegacyEndpointFallback, None)
        );
    }

    #[tokio::test]
    async fn resolve_metadata_does_not_report_the_protected_resource_of_an_earlier_resolution() {
        let mut responses = vec![
            challenge_response(
                r#"Bearer resource_metadata="https://mcp.example.com/.well-known/oauth-protected-resource/mcp""#,
            ),
            http_response(
                200,
                serde_json::json!({
                    "resource": "https://mcp.example.com/mcp",
                    "authorization_servers": ["https://auth.example.com"],
                    "scopes_supported": ["mcp:read"]
                }),
            ),
            authorization_server_metadata("https://auth.example.com"),
        ];
        // the second resolution finds nothing published anywhere
        responses.extend(std::iter::repeat_with(|| empty_response(404)).take(10));
        let manager = AuthorizationManager::new_with_oauth_http_client(
            "https://mcp.example.com/mcp",
            Arc::new(RecordingOAuthHttpClient::with_responses(responses)),
        )
        .await
        .unwrap();
        manager.resolve_metadata().await.unwrap();

        let resolution = manager.resolve_metadata().await.unwrap();

        assert_eq!(
            (resolution.source, resolution.protected_resource),
            (AuthorizationMetadataSource::LegacyEndpointFallback, None)
        );
    }

    #[tokio::test]
    async fn resolve_metadata_from_challenge_follows_cross_origin_resource_metadata() {
        let client = RecordingOAuthHttpClient::with_responses(vec![
            http_response(
                200,
                serde_json::json!({
                    "resource": "https://mcp.example.com/mcp",
                    "authorization_servers": ["https://auth.example.com"]
                }),
            ),
            http_response(
                200,
                serde_json::json!({
                    "issuer": "https://auth.example.com",
                    "authorization_endpoint": "https://auth.example.com/authorize",
                    "token_endpoint": "https://auth.example.com/token"
                }),
            ),
        ]);
        let manager = AuthorizationManager::new_with_oauth_http_client(
            "https://mcp.example.com/mcp",
            Arc::new(client.clone()),
        )
        .await
        .unwrap();

        let resolution = manager
            .resolve_metadata_from_challenge(Some(
                r#"Bearer resource_metadata="https://prm.example.net/.well-known/oauth-protected-resource/mcp""#,
            ))
            .await
            .unwrap();

        assert_eq!(
            (
                resolution.source,
                resolution.metadata.token_endpoint.as_str(),
                client.requests().first().map(|request| request.uri.clone()),
            ),
            (
                AuthorizationMetadataSource::ProtectedResourceMetadata,
                "https://auth.example.com/token",
                Some(
                    "https://prm.example.net/.well-known/oauth-protected-resource/mcp".to_string()
                ),
            )
        );
    }

    #[tokio::test]
    async fn resolve_metadata_from_challenge_honors_private_address_opt_in() {
        let client = RecordingOAuthHttpClient::with_responses(vec![
            http_response(
                200,
                serde_json::json!({
                    "resource": "https://mcp.corp/mcp",
                    "authorization_servers": ["https://auth.example.com"]
                }),
            ),
            http_response(
                200,
                serde_json::json!({
                    "issuer": "https://auth.example.com",
                    "authorization_endpoint": "https://auth.example.com/authorize",
                    "token_endpoint": "https://auth.example.com/token"
                }),
            ),
        ]);
        let mut manager = AuthorizationManager::new_with_oauth_http_client(
            "https://mcp.corp/mcp",
            Arc::new(client.clone()),
        )
        .await
        .unwrap();
        manager.allow_private_metadata_addresses = true;

        let resolution = manager
            .resolve_metadata_from_challenge(Some(
                r#"Bearer resource_metadata="https://10.0.0.9/.well-known/oauth-protected-resource/mcp""#,
            ))
            .await
            .unwrap();

        assert_eq!(
            (
                resolution.source,
                client.requests().first().map(|request| request.uri.clone()),
            ),
            (
                AuthorizationMetadataSource::ProtectedResourceMetadata,
                Some("https://10.0.0.9/.well-known/oauth-protected-resource/mcp".to_string()),
            )
        );
    }

    #[tokio::test]
    async fn resolve_metadata_from_challenge_falls_back_without_metadata_pointer() {
        let client = RecordingOAuthHttpClient::with_responses(vec![
            empty_response(404),
            empty_response(404),
            empty_response(404),
            empty_response(404),
        ]);
        let manager = AuthorizationManager::new_with_oauth_http_client(
            "https://legacy.example.com/",
            Arc::new(client),
        )
        .await
        .unwrap();

        let resolution = manager
            .resolve_metadata_from_challenge(Some(r#"Bearer scope="mcp:basic""#))
            .await
            .unwrap();

        assert_eq!(
            (resolution.source, manager.select_scopes(None, &[]),),
            (
                AuthorizationMetadataSource::LegacyEndpointFallback,
                vec!["mcp:basic".to_string()],
            )
        );
    }

    #[tokio::test]
    async fn resolve_metadata_reports_authorization_server_metadata() {
        let client = RecordingOAuthHttpClient::with_responses(vec![
            empty_response(404),
            empty_response(404),
            empty_response(404),
            http_response(
                200,
                serde_json::json!({
                    "issuer": "https://mcp.example.com",
                    "authorization_endpoint": "https://mcp.example.com/oauth/authorize",
                    "token_endpoint": "https://mcp.example.com/oauth/token"
                }),
            ),
        ]);
        let manager = AuthorizationManager::new_with_oauth_http_client(
            "https://mcp.example.com/",
            Arc::new(client),
        )
        .await
        .unwrap();

        let resolution = manager.resolve_metadata().await.unwrap();

        assert_eq!(
            (
                resolution.source,
                resolution.metadata.token_endpoint.as_str(),
            ),
            (
                AuthorizationMetadataSource::AuthorizationServerMetadata,
                "https://mcp.example.com/oauth/token",
            )
        );
    }

    #[tokio::test]
    async fn resolve_metadata_reaches_the_well_known_document_past_a_non_metadata_base_url() {
        let client = RecordingOAuthHttpClient::with_responses(vec![
            // the MCP endpoint answers GET with a health payload, not metadata
            http_response(
                200,
                serde_json::json!({"status": "healthy", "message": "MCP server is running"}),
            ),
            // the well-known candidate carries the real document
            http_response(
                200,
                serde_json::json!({
                    "resource": "https://mcp.example.com/",
                    "authorization_servers": ["https://auth.example.com"]
                }),
            ),
            http_response(
                200,
                serde_json::json!({
                    "issuer": "https://auth.example.com",
                    "authorization_endpoint": "https://auth.example.com/authorize",
                    "token_endpoint": "https://auth.example.com/token"
                }),
            ),
        ]);
        let recorder = client.clone();
        let manager = AuthorizationManager::new_with_oauth_http_client(
            "https://mcp.example.com/",
            Arc::new(client),
        )
        .await
        .unwrap();

        let resolution = manager.resolve_metadata().await.unwrap();

        assert_eq!(
            (
                resolution.source,
                resolution.metadata.token_endpoint.as_str(),
            ),
            (
                AuthorizationMetadataSource::ProtectedResourceMetadata,
                "https://auth.example.com/token",
            )
        );
        assert!(
            recorder.requests().iter().any(|request| {
                request.uri == "https://mcp.example.com/.well-known/oauth-protected-resource"
            }),
            "the well-known candidate was never probed: {:?}",
            recorder.requests()
        );
    }

    #[tokio::test]
    async fn resolve_metadata_ignores_a_well_known_url_that_is_not_a_metadata_document() {
        let health = || {
            http_response(
                200,
                serde_json::json!({"status": "healthy", "message": "MCP server is running"}),
            )
        };
        let client = RecordingOAuthHttpClient::with_responses(vec![
            // the MCP endpoint answers GET with a health payload, not metadata
            health(),
            // so does the well-known candidate
            health(),
            http_response(
                200,
                serde_json::json!({
                    "issuer": "https://mcp.example.com",
                    "authorization_endpoint": "https://mcp.example.com/oauth/authorize",
                    "token_endpoint": "https://mcp.example.com/oauth/token"
                }),
            ),
        ]);
        let manager = AuthorizationManager::new_with_oauth_http_client(
            "https://mcp.example.com/",
            Arc::new(client),
        )
        .await
        .unwrap();

        let resolution = manager.resolve_metadata().await.unwrap();

        assert_eq!(
            (
                resolution.source,
                resolution.metadata.token_endpoint.as_str(),
            ),
            (
                AuthorizationMetadataSource::AuthorizationServerMetadata,
                "https://mcp.example.com/oauth/token",
            )
        );
    }

    #[tokio::test]
    async fn resolve_metadata_tries_the_next_well_known_candidate_past_a_non_metadata_document() {
        let client = RecordingOAuthHttpClient::with_responses(vec![
            // the MCP endpoint answers GET with a health payload, not metadata
            http_response(
                200,
                serde_json::json!({"status": "healthy", "message": "MCP server is running"}),
            ),
            // so does the first well-known candidate
            http_response(
                200,
                serde_json::json!({"status": "healthy", "message": "MCP server is running"}),
            ),
            // the second candidate carries the real document
            http_response(
                200,
                serde_json::json!({
                    "resource": "https://mcp.example.com/mcp",
                    "authorization_servers": ["https://auth.example.com"]
                }),
            ),
            http_response(
                200,
                serde_json::json!({
                    "issuer": "https://auth.example.com",
                    "authorization_endpoint": "https://auth.example.com/authorize",
                    "token_endpoint": "https://auth.example.com/token"
                }),
            ),
        ]);
        let recorder = client.clone();
        let manager = AuthorizationManager::new_with_oauth_http_client(
            "https://mcp.example.com/mcp",
            Arc::new(client),
        )
        .await
        .unwrap();

        let resolution = manager.resolve_metadata().await.unwrap();

        assert_eq!(
            (
                resolution.source,
                resolution.metadata.token_endpoint.as_str(),
            ),
            (
                AuthorizationMetadataSource::ProtectedResourceMetadata,
                "https://auth.example.com/token",
            )
        );
        let document_requests = recorder
            .requests()
            .iter()
            .filter(|request| {
                request.uri == "https://mcp.example.com/mcp/.well-known/oauth-protected-resource"
            })
            .count();
        assert_eq!(
            document_requests,
            1,
            "the candidate holding the document should be requested exactly once: {:?}",
            recorder.requests()
        );
    }

    #[tokio::test]
    async fn resolve_metadata_from_challenge_reports_an_advertised_url_without_metadata() {
        let mut responses = vec![http_response(200, serde_json::json!({}))];
        // enough responses for the fallback to reach the legacy endpoints, so that
        // treating the document as a soft failure would resolve rather than error
        responses.extend(std::iter::repeat_with(|| empty_response(404)).take(8));
        let client = RecordingOAuthHttpClient::with_responses(responses);
        let manager = AuthorizationManager::new_with_oauth_http_client(
            "https://mcp.example.com/mcp",
            Arc::new(client),
        )
        .await
        .unwrap();

        let error = manager
            .resolve_metadata_from_challenge(Some(
                r#"Bearer resource_metadata="https://mcp.example.com/.well-known/oauth-protected-resource""#,
            ))
            .await
            .unwrap_err();

        assert_eq!(
            error.to_string(),
            "Protected resource metadata at https://mcp.example.com/.well-known/oauth-protected-resource is unusable: the document carries neither `resource` nor an authorization server reference"
        );
        assert!(matches!(
            &error,
            AuthError::ProtectedResourceMetadataInvalid {
                url,
                reason
            } if url.as_str() == "https://mcp.example.com/.well-known/oauth-protected-resource"
                && matches!(reason.as_ref(), ProtectedResourceMetadataInvalidReason::NotAMetadataDocument)
        ));
    }

    #[tokio::test]
    async fn resolve_metadata_tries_the_next_well_known_candidate_past_an_unusable_document() {
        let client = RecordingOAuthHttpClient::with_responses(vec![
            // the MCP endpoint answers GET with a health payload, not metadata
            http_response(
                200,
                serde_json::json!({"status": "healthy", "message": "MCP server is running"}),
            ),
            // a catch-all handler answers the first candidate with its own error
            // shape, which carries a `resource` that only validation rejects
            http_response(
                200,
                serde_json::json!({
                    "error": "not_found",
                    "resource": "/.well-known/oauth-protected-resource"
                }),
            ),
            // the second candidate carries the real document
            http_response(
                200,
                serde_json::json!({
                    "resource": "https://mcp.example.com/mcp",
                    "authorization_servers": ["https://auth.example.com"]
                }),
            ),
            http_response(
                200,
                serde_json::json!({
                    "issuer": "https://auth.example.com",
                    "authorization_endpoint": "https://auth.example.com/authorize",
                    "token_endpoint": "https://auth.example.com/token"
                }),
            ),
        ]);
        let recorder = client.clone();
        let manager = AuthorizationManager::new_with_oauth_http_client(
            "https://mcp.example.com/mcp",
            Arc::new(client),
        )
        .await
        .unwrap();

        let resolution = manager.resolve_metadata().await.unwrap();

        assert_eq!(
            (
                resolution.source,
                resolution.metadata.token_endpoint.as_str(),
            ),
            (
                AuthorizationMetadataSource::ProtectedResourceMetadata,
                "https://auth.example.com/token",
            )
        );
        assert!(
            recorder.requests().iter().any(|request| {
                request.uri == "https://mcp.example.com/mcp/.well-known/oauth-protected-resource"
            }),
            "the candidate after the rejected one was never probed: {:?}",
            recorder.requests()
        );
    }

    #[tokio::test]
    async fn resolve_metadata_probes_the_candidates_past_an_advertised_url_that_is_not_served() {
        let challenge = oauth2::http::Response::builder()
            .status(401)
            .header(
                "www-authenticate",
                r#"Bearer resource_metadata="https://mcp.example.com/prm""#,
            )
            .body(Vec::new())
            .unwrap();
        let client = RecordingOAuthHttpClient::with_responses(vec![
            challenge,
            // the advertised url is not where the document is served
            empty_response(404),
            // neither is the first candidate
            empty_response(404),
            // the second candidate carries the document
            http_response(
                200,
                serde_json::json!({
                    "resource": "https://mcp.example.com/mcp",
                    "authorization_servers": ["https://auth.example.com"]
                }),
            ),
            http_response(
                200,
                serde_json::json!({
                    "issuer": "https://auth.example.com",
                    "authorization_endpoint": "https://auth.example.com/authorize",
                    "token_endpoint": "https://auth.example.com/token"
                }),
            ),
        ]);
        let recorder = client.clone();
        let manager = AuthorizationManager::new_with_oauth_http_client(
            "https://mcp.example.com/mcp",
            Arc::new(client),
        )
        .await
        .unwrap();

        let resolution = manager.resolve_metadata().await.unwrap();

        assert_eq!(
            (
                resolution.source,
                resolution.metadata.token_endpoint.as_str(),
            ),
            (
                AuthorizationMetadataSource::ProtectedResourceMetadata,
                "https://auth.example.com/token",
            )
        );
        assert!(
            recorder.requests().iter().any(|request| {
                request.uri == "https://mcp.example.com/mcp/.well-known/oauth-protected-resource"
            }),
            "the candidates were skipped after the advertised url answered 404: {:?}",
            recorder.requests()
        );
    }

    #[tokio::test]
    async fn resolve_metadata_requests_an_advertised_url_that_is_also_a_candidate_once() {
        let challenge = oauth2::http::Response::builder()
            .status(401)
            .header(
                "www-authenticate",
                r#"Bearer resource_metadata="https://mcp.example.com/.well-known/oauth-protected-resource""#,
            )
            .body(Vec::new())
            .unwrap();
        let mut responses = vec![
            // the MCP endpoint answers GET with a health payload, not metadata
            http_response(
                200,
                serde_json::json!({"status": "healthy", "message": "MCP server is running"}),
            ),
            // the first candidate points at the last candidate of the same run
            challenge,
        ];
        // the document is served nowhere, so the run walks every candidate and
        // settles on the legacy endpoints
        responses.extend(std::iter::repeat_with(|| empty_response(404)).take(10));
        let client = RecordingOAuthHttpClient::with_responses(responses);
        let recorder = client.clone();
        let manager = AuthorizationManager::new_with_oauth_http_client(
            "https://mcp.example.com/mcp",
            Arc::new(client),
        )
        .await
        .unwrap();

        let resolution = manager.resolve_metadata().await.unwrap();

        assert_eq!(
            resolution.source,
            AuthorizationMetadataSource::LegacyEndpointFallback
        );
        let advertised_requests = recorder
            .requests()
            .iter()
            .filter(|request| {
                request.uri == "https://mcp.example.com/.well-known/oauth-protected-resource"
            })
            .count();
        assert_eq!(
            advertised_requests,
            1,
            "the url the challenge named was requested again as a candidate: {:?}",
            recorder.requests()
        );
    }

    #[tokio::test]
    async fn resolve_metadata_requests_an_authorization_server_named_twice_once() {
        let mut responses = vec![
            // the MCP endpoint answers GET with a health payload, not metadata
            http_response(
                200,
                serde_json::json!({"status": "healthy", "message": "MCP server is running"}),
            ),
            // the document names the same authorization server in both the singular
            // draft field and the list
            http_response(
                200,
                serde_json::json!({
                    "resource": "https://mcp.example.com/",
                    "authorization_server": "https://auth.example.com",
                    "authorization_servers": ["https://auth.example.com"]
                }),
            ),
        ];
        // the authorization server publishes no metadata; more 404s than the walk
        // can use, so that requesting it twice would show up in the sequence
        responses.extend(std::iter::repeat_with(|| empty_response(404)).take(10));
        let client = RecordingOAuthHttpClient::with_responses(responses);
        let recorder = client.clone();
        let manager = AuthorizationManager::new_with_oauth_http_client(
            "https://mcp.example.com/",
            Arc::new(client),
        )
        .await
        .unwrap();

        manager.resolve_metadata().await.unwrap_err();

        let requests = recorder.requests();
        let requested: Vec<_> = requests
            .iter()
            .map(|request| request.uri.as_str())
            .collect();
        assert_eq!(
            requested,
            [
                "https://mcp.example.com/",
                "https://mcp.example.com/.well-known/oauth-protected-resource",
                "https://auth.example.com/.well-known/oauth-authorization-server",
                "https://auth.example.com/.well-known/openid-configuration",
            ]
        );
    }

    #[tokio::test]
    async fn resolve_metadata_reports_named_authorization_servers_that_publish_no_metadata() {
        let mut responses = vec![
            // the MCP endpoint answers GET with a health payload, not metadata
            http_response(
                200,
                serde_json::json!({"status": "healthy", "message": "MCP server is running"}),
            ),
            // the document names two authorization servers
            http_response(
                200,
                serde_json::json!({
                    "resource": "https://mcp.example.com/",
                    "authorization_servers": ["https://auth.example.com", "https://sso.example.com"]
                }),
            ),
        ];
        // neither publishes metadata; the surplus 404s would let the run reach the
        // resource host's own well-known urls and the legacy endpoints if it kept going
        responses.extend(std::iter::repeat_with(|| empty_response(404)).take(10));
        let client = RecordingOAuthHttpClient::with_responses(responses);
        let recorder = client.clone();
        let manager = AuthorizationManager::new_with_oauth_http_client(
            "https://mcp.example.com/",
            Arc::new(client),
        )
        .await
        .unwrap();

        let error = manager.resolve_metadata().await.unwrap_err();

        assert_eq!(
            error.to_string(),
            "Protected resource metadata at https://mcp.example.com/.well-known/oauth-protected-resource names authorization servers https://auth.example.com, https://sso.example.com, but none published usable metadata"
        );
        assert!(matches!(
            error,
            AuthError::AuthorizationServersUnavailable {
                resource_metadata_url,
                authorization_servers
            } if resource_metadata_url.as_str()
                    == "https://mcp.example.com/.well-known/oauth-protected-resource"
                && authorization_servers
                    == ["https://auth.example.com", "https://sso.example.com"]
        ));
        let requests = recorder.requests();
        let requested: Vec<_> = requests
            .iter()
            .map(|request| request.uri.as_str())
            .collect();
        assert_eq!(
            requested,
            [
                "https://mcp.example.com/",
                "https://mcp.example.com/.well-known/oauth-protected-resource",
                "https://auth.example.com/.well-known/oauth-authorization-server",
                "https://auth.example.com/.well-known/openid-configuration",
                "https://sso.example.com/.well-known/oauth-authorization-server",
                "https://sso.example.com/.well-known/openid-configuration",
            ]
        );
    }

    #[tokio::test]
    async fn resolve_metadata_keeps_falling_back_when_the_document_names_no_authorization_server() {
        let mut responses = vec![
            // the MCP endpoint answers GET with a health payload, not metadata
            http_response(
                200,
                serde_json::json!({"status": "healthy", "message": "MCP server is running"}),
            ),
            // the document says nothing about where to authorize
            http_response(
                200,
                serde_json::json!({"resource": "https://mcp.example.com/"}),
            ),
        ];
        responses.extend(std::iter::repeat_with(|| empty_response(404)).take(10));
        let client = RecordingOAuthHttpClient::with_responses(responses);
        let manager = AuthorizationManager::new_with_oauth_http_client(
            "https://mcp.example.com/",
            Arc::new(client),
        )
        .await
        .unwrap();

        let resolution = manager.resolve_metadata().await.unwrap();

        assert_eq!(
            resolution.source,
            AuthorizationMetadataSource::LegacyEndpointFallback
        );
    }

    #[tokio::test]
    async fn resolve_metadata_tries_the_next_candidate_past_a_pointer_found_while_guessing() {
        let challenge = oauth2::http::Response::builder()
            .status(401)
            .header(
                "www-authenticate",
                r#"Bearer resource_metadata="https://mcp.example.com/prm""#,
            )
            .body(Vec::new())
            .unwrap();
        let client = RecordingOAuthHttpClient::with_responses(vec![
            // the MCP endpoint answers GET with a health payload, not metadata
            http_response(
                200,
                serde_json::json!({"status": "healthy", "message": "MCP server is running"}),
            ),
            // auth sits in front of the first candidate and its challenge names a url
            challenge,
            // which serves something that is not the document
            http_response(200, serde_json::json!({})),
            // the second candidate carries the real document
            http_response(
                200,
                serde_json::json!({
                    "resource": "https://mcp.example.com/mcp",
                    "authorization_servers": ["https://auth.example.com"]
                }),
            ),
            http_response(
                200,
                serde_json::json!({
                    "issuer": "https://auth.example.com",
                    "authorization_endpoint": "https://auth.example.com/authorize",
                    "token_endpoint": "https://auth.example.com/token"
                }),
            ),
        ]);
        let recorder = client.clone();
        let manager = AuthorizationManager::new_with_oauth_http_client(
            "https://mcp.example.com/mcp",
            Arc::new(client),
        )
        .await
        .unwrap();

        let resolution = manager.resolve_metadata().await.unwrap();

        assert_eq!(
            (
                resolution.source,
                resolution.metadata.token_endpoint.as_str(),
            ),
            (
                AuthorizationMetadataSource::ProtectedResourceMetadata,
                "https://auth.example.com/token",
            )
        );
        let requests = recorder.requests();
        let requested: Vec<_> = requests
            .iter()
            .map(|request| request.uri.as_str())
            .collect();
        assert_eq!(
            requested,
            [
                "https://mcp.example.com/mcp",
                "https://mcp.example.com/.well-known/oauth-protected-resource/mcp",
                "https://mcp.example.com/prm",
                "https://mcp.example.com/mcp/.well-known/oauth-protected-resource",
                "https://auth.example.com/.well-known/oauth-authorization-server",
            ]
        );
    }

    #[rstest]
    #[case::protected_resource_metadata(
        AuthorizationMetadataSource::ProtectedResourceMetadata,
        true
    )]
    #[case::authorization_server_metadata(
        AuthorizationMetadataSource::AuthorizationServerMetadata,
        true
    )]
    #[case::legacy_endpoint_fallback(AuthorizationMetadataSource::LegacyEndpointFallback, false)]
    fn is_discovered_is_false_only_for_the_legacy_fallback(
        #[case] source: AuthorizationMetadataSource,
        #[case] expected: bool,
    ) {
        assert_eq!(source.is_discovered(), expected);
    }

    fn preregistered_as_metadata_response() -> HttpResponse {
        http_response(
            200,
            serde_json::json!({
                "issuer": "https://auth.example.com",
                "authorization_endpoint": "https://auth.example.com/authorize",
                "token_endpoint": "https://auth.example.com/token",
                "registration_endpoint": "https://auth.example.com/register",
                "scopes_supported": ["read", "write", "offline_access"]
            }),
        )
    }

    /// discovery responses for the preregistered-client tests: a 401 challenge
    /// pointing at protected resource metadata, the PRM document, then the
    /// authorization server metadata.
    fn preregistered_discovery_responses() -> Vec<HttpResponse> {
        let challenge = oauth2::http::Response::builder()
            .status(401)
            .header(
                "www-authenticate",
                r#"Bearer resource_metadata="https://mcp.example.com/.well-known/oauth-protected-resource""#,
            )
            .body(Vec::new())
            .unwrap();
        vec![
            challenge,
            http_response(
                200,
                serde_json::json!({
                    "resource": "https://mcp.example.com/mcp",
                    "authorization_servers": ["https://auth.example.com"]
                }),
            ),
            preregistered_as_metadata_response(),
        ]
    }

    fn auth_url_query(auth_url: &str) -> HashMap<String, String> {
        Url::parse(auth_url)
            .unwrap()
            .query_pairs()
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect()
    }

    #[tokio::test]
    async fn preregistered_client_skips_registration_endpoint() {
        let client = RecordingOAuthHttpClient::with_responses(preregistered_discovery_responses());
        let mut state = super::OAuthState::new_with_oauth_http_client(
            "https://mcp.example.com/mcp",
            Arc::new(client.clone()),
        )
        .await
        .unwrap();

        let request = AuthorizationRequest::new("http://localhost:8080/callback")
            .with_preregistered_client("preregistered-client")
            .with_client_secret("secret")
            .with_scopes(["read"]);
        state.start_authorization(request).await.unwrap();

        // the registration endpoint was advertised but must not be called
        let requests = client.requests();
        assert!(
            requests
                .iter()
                .all(|request| !request.uri.contains("/register")),
            "registration endpoint should not be called: {requests:?}"
        );

        let auth_url = state.get_authorization_url().await.unwrap();
        let query = auth_url_query(&auth_url);
        assert_eq!(query.get("client_id").unwrap(), "preregistered-client");
        assert!(matches!(state, super::OAuthState::Session(_)));
    }

    #[tokio::test]
    async fn preregistered_client_uses_metadata_resource_when_server_url_has_query() {
        let client = RecordingOAuthHttpClient::with_responses(preregistered_discovery_responses());
        let mut state = super::OAuthState::new_with_oauth_http_client(
            "https://mcp.example.com/mcp?oauth=initialize",
            Arc::new(client.clone()),
        )
        .await
        .unwrap();

        let request = AuthorizationRequest::new("http://localhost:8080/callback")
            .with_preregistered_client("preregistered-client");
        state.start_authorization(request).await.unwrap();

        let auth_url = state.get_authorization_url().await.unwrap();
        let query = auth_url_query(&auth_url);
        assert_eq!(
            query.get("resource").map(String::as_str),
            Some("https://mcp.example.com/mcp")
        );
        assert_eq!(
            client.requests()[0].uri,
            "https://mcp.example.com/mcp?oauth=initialize"
        );
    }

    #[tokio::test]
    async fn authorization_session_selects_default_scopes_when_none_provided() {
        let client = RecordingOAuthHttpClient::with_responses(preregistered_discovery_responses());
        let mut manager = AuthorizationManager::new_with_oauth_http_client(
            "https://mcp.example.com/mcp",
            Arc::new(client),
        )
        .await
        .unwrap();
        manager.metadata = Some(manager.resolve_metadata().await.unwrap().metadata);

        let request = AuthorizationRequest::new("http://localhost:8080/callback")
            .with_preregistered_client("preregistered-client");
        let session = match AuthorizationSession::new(manager, request).await {
            Ok(session) => session,
            Err((_, error)) => panic!("authorization session creation failed: {error}"),
        };

        // Empty request scopes fall back to the discovered scopes_supported.
        let query = auth_url_query(&session.auth_url);
        assert_eq!(query.get("scope").unwrap(), "read write offline_access");
    }

    #[rstest]
    #[case::legacy(false, Some("read"), Some(&["read", "write"][..]), &[], Some("read write offline_access"))]
    #[case::initial(true, Some("read"), Some(&["read", "write"][..]), &[], Some("read offline_access"))]
    #[case::resource(true, None, Some(&["read", "write"][..]), &[], Some("read write offline_access"))]
    #[case::missing(true, None, None, &[], None)]
    #[case::explicit(true, Some("read"), Some(&["read", "write"][..]), &["custom"], Some("custom offline_access"))]
    #[tokio::test]
    async fn oauth_state_uses_requested_scope_selection(
        #[case] opt_in: bool,
        #[case] challenge_scope: Option<&str>,
        #[case] resource_scopes: Option<&[&str]>,
        #[case] explicit_scopes: &[&str],
        #[case] expected_scope: Option<&str>,
    ) {
        let mut challenge = r#"Bearer resource_metadata="/metadata""#.to_string();
        if let Some(scope) = challenge_scope {
            challenge.push_str(&format!(r#", scope="{scope}""#));
        }
        let mut resource_metadata = serde_json::json!({
            "resource": "https://mcp.example.com/mcp",
            "authorization_servers": ["https://auth.example.com"]
        });
        if let Some(scopes) = resource_scopes {
            resource_metadata["scopes_supported"] = serde_json::json!(scopes);
        }
        let client = RecordingOAuthHttpClient::with_responses(vec![
            challenge_response(&challenge),
            http_response(200, resource_metadata),
            preregistered_as_metadata_response(),
        ]);
        let mut state = super::OAuthState::new_with_oauth_http_client(
            "https://mcp.example.com/mcp",
            Arc::new(client),
        )
        .await
        .unwrap();

        let mut request = AuthorizationRequest::new("http://localhost:8080/callback")
            .with_preregistered_client("preregistered-client")
            .with_scopes(explicit_scopes.iter().copied());
        if opt_in {
            request = request.with_initial_scope_selection();
        }
        state.start_authorization(request).await.unwrap();

        let query = auth_url_query(&state.get_authorization_url().await.unwrap());
        assert_eq!(query.get("scope").map(String::as_str), expected_scope);
    }

    #[tokio::test]
    async fn oauth_state_uses_initial_scopes_from_supplied_challenge() {
        let client = RecordingOAuthHttpClient::with_responses(vec![
            http_response(
                200,
                serde_json::json!({
                    "resource": "https://mcp.example.com/mcp",
                    "authorization_servers": ["https://auth.example.com"],
                    "scopes_supported": ["read", "write"]
                }),
            ),
            preregistered_as_metadata_response(),
        ]);
        let mut state = super::OAuthState::new_with_oauth_http_client(
            "https://mcp.example.com/mcp",
            Arc::new(client.clone()),
        )
        .await
        .unwrap();

        let request = AuthorizationRequest::new("http://localhost:8080/callback")
            .with_preregistered_client("preregistered-client")
            .with_challenge(r#"Bearer resource_metadata="/metadata", scope="read""#)
            .with_initial_scope_selection();
        state.start_authorization(request).await.unwrap();

        let query = auth_url_query(&state.get_authorization_url().await.unwrap());
        assert_eq!(query.get("scope").unwrap(), "read offline_access");
        assert_eq!(client.requests()[0].uri, "https://mcp.example.com/metadata");
    }

    #[tokio::test]
    async fn preregistered_client_uses_explicit_scopes_and_adds_offline_access() {
        let client = RecordingOAuthHttpClient::with_responses(preregistered_discovery_responses());
        let mut state = super::OAuthState::new_with_oauth_http_client(
            "https://mcp.example.com/mcp",
            Arc::new(client.clone()),
        )
        .await
        .unwrap();

        let request = AuthorizationRequest::new("http://localhost:8080/callback")
            .with_preregistered_client("preregistered-client")
            .with_scopes(["read"]);
        state.start_authorization(request).await.unwrap();

        // explicit scopes are preserved; offline_access is appended per SEP-2207
        let auth_url = state.get_authorization_url().await.unwrap();
        let query = auth_url_query(&auth_url);
        assert_eq!(query.get("scope").unwrap(), "read offline_access");
    }

    #[tokio::test]
    async fn preregistered_client_recovers_unauthorized_state_after_discovery_failure() {
        // first discovery attempt fails: protected resource metadata reports a
        // mismatched resource identifier, which discover_metadata rejects
        let challenge = oauth2::http::Response::builder()
            .status(401)
            .header(
                "www-authenticate",
                r#"Bearer resource_metadata="https://mcp.example.com/.well-known/oauth-protected-resource""#,
            )
            .body(Vec::new())
            .unwrap();
        let client = RecordingOAuthHttpClient::with_responses(vec![
            challenge,
            http_response(
                200,
                serde_json::json!({
                    "resource": "https://other.example.com/mcp",
                    "authorization_servers": ["https://auth.example.com"]
                }),
            ),
        ]);
        let mut state = super::OAuthState::new_with_oauth_http_client(
            "https://mcp.example.com/mcp",
            Arc::new(client.clone()),
        )
        .await
        .unwrap();

        let request = AuthorizationRequest::new("http://localhost:8080/callback")
            .with_preregistered_client("preregistered-client")
            .with_scopes(["read"]);
        let err = state
            .start_authorization(request.clone())
            .await
            .unwrap_err();
        assert!(!matches!(err, AuthError::InternalError(_)), "{err:?}");
        assert!(
            matches!(state, super::OAuthState::Unauthorized(_)),
            "state should return to Unauthorized after a transient failure"
        );

        // retrying with the same state succeeds once the server responds
        client
            .responses
            .lock()
            .unwrap()
            .extend(preregistered_discovery_responses());
        state.start_authorization(request).await.unwrap();
        assert!(matches!(state, super::OAuthState::Session(_)));
    }

    fn cimd_as_metadata_response() -> HttpResponse {
        http_response(
            200,
            serde_json::json!({
                "issuer": "https://auth.example.com",
                "authorization_endpoint": "https://auth.example.com/authorize",
                "token_endpoint": "https://auth.example.com/token",
                "registration_endpoint": "https://auth.example.com/register",
                "scopes_supported": ["read", "write", "offline_access"],
                "client_id_metadata_document_supported": true
            }),
        )
    }

    /// discovery responses like [`preregistered_discovery_responses`] but the
    /// authorization server advertises CIMD support.
    fn cimd_discovery_responses() -> Vec<HttpResponse> {
        let challenge = oauth2::http::Response::builder()
            .status(401)
            .header(
                "www-authenticate",
                r#"Bearer resource_metadata="https://mcp.example.com/.well-known/oauth-protected-resource""#,
            )
            .body(Vec::new())
            .unwrap();
        vec![
            challenge,
            http_response(
                200,
                serde_json::json!({
                    "resource": "https://mcp.example.com/mcp",
                    "authorization_servers": ["https://auth.example.com"]
                }),
            ),
            cimd_as_metadata_response(),
        ]
    }

    #[tokio::test]
    async fn preregistered_client_takes_priority_over_cimd() {
        // server supports CIMD and the request carries both pre-registered
        // credentials and a client metadata URL: pre-registration wins
        let client = RecordingOAuthHttpClient::with_responses(cimd_discovery_responses());
        let mut state = super::OAuthState::new_with_oauth_http_client(
            "https://mcp.example.com/mcp",
            Arc::new(client.clone()),
        )
        .await
        .unwrap();

        let request = AuthorizationRequest::new("http://localhost:8080/callback")
            .with_preregistered_client("preregistered-client")
            .with_client_metadata_url("https://client.example.com/client-metadata.json")
            .with_scopes(["read"]);
        state.start_authorization(request).await.unwrap();

        let requests = client.requests();
        assert!(
            requests
                .iter()
                .all(|request| !request.uri.contains("/register")),
            "registration endpoint should not be called: {requests:?}"
        );
        let auth_url = state.get_authorization_url().await.unwrap();
        let query = auth_url_query(&auth_url);
        assert_eq!(query.get("client_id").unwrap(), "preregistered-client");
    }

    #[tokio::test]
    async fn cimd_used_when_server_advertises_support() {
        let client = RecordingOAuthHttpClient::with_responses(cimd_discovery_responses());
        let mut state = super::OAuthState::new_with_oauth_http_client(
            "https://mcp.example.com/mcp",
            Arc::new(client.clone()),
        )
        .await
        .unwrap();

        let request = AuthorizationRequest::new("http://localhost:8080/callback")
            .with_client_metadata_url("https://client.example.com/client-metadata.json")
            .with_scopes(["read"]);
        state.start_authorization(request).await.unwrap();

        // CIMD takes priority over the advertised registration endpoint
        let requests = client.requests();
        assert!(
            requests
                .iter()
                .all(|request| !request.uri.contains("/register")),
            "registration endpoint should not be called: {requests:?}"
        );
        let auth_url = state.get_authorization_url().await.unwrap();
        let query = auth_url_query(&auth_url);
        assert_eq!(
            query.get("client_id").unwrap(),
            "https://client.example.com/client-metadata.json"
        );
    }

    #[rstest]
    #[case::uppercase_host("https://CLIENT.example.com/client.json")]
    #[case::default_port("https://client.example.com:443/client.json")]
    #[tokio::test]
    async fn cimd_sends_client_metadata_url_as_written(#[case] client_metadata_url: &str) {
        let client = RecordingOAuthHttpClient::with_responses(cimd_discovery_responses());
        let mut state = super::OAuthState::new_with_oauth_http_client(
            "https://mcp.example.com/mcp",
            Arc::new(client.clone()),
        )
        .await
        .unwrap();

        let request = AuthorizationRequest::new("http://localhost:8080/callback")
            .with_client_metadata_url(client_metadata_url)
            .with_scopes(["read"]);
        state.start_authorization(request).await.unwrap();

        let auth_url = state.get_authorization_url().await.unwrap();
        let query = auth_url_query(&auth_url);
        assert_eq!(query.get("client_id").unwrap(), client_metadata_url);
    }

    #[tokio::test]
    async fn cimd_falls_back_to_dcr_when_server_lacks_support() {
        // server does not advertise client_id_metadata_document_supported, so
        // the client metadata URL is ignored and DCR is used instead
        let mut responses = preregistered_discovery_responses();
        responses.push(http_response(
            201,
            serde_json::json!({
                "client_id": "dcr-client",
                "redirect_uris": ["http://localhost:8080/callback"]
            }),
        ));
        let client = RecordingOAuthHttpClient::with_responses(responses);
        let mut state = super::OAuthState::new_with_oauth_http_client(
            "https://mcp.example.com/mcp",
            Arc::new(client.clone()),
        )
        .await
        .unwrap();

        let request = AuthorizationRequest::new("http://localhost:8080/callback")
            .with_client_metadata_url("https://client.example.com/client-metadata.json")
            .with_scopes(["read"]);
        state.start_authorization(request).await.unwrap();

        let requests = client.requests();
        assert!(
            requests
                .iter()
                .any(|request| request.uri.contains("/register")),
            "registration endpoint should be called: {requests:?}"
        );
        let auth_url = state.get_authorization_url().await.unwrap();
        let query = auth_url_query(&auth_url);
        assert_eq!(query.get("client_id").unwrap(), "dcr-client");
    }

    #[tokio::test]
    async fn dcr_used_when_no_identity_material_is_provided() {
        let mut responses = preregistered_discovery_responses();
        responses.push(http_response(
            201,
            serde_json::json!({
                "client_id": "dcr-client",
                "redirect_uris": ["http://localhost:8080/callback"]
            }),
        ));
        let client = RecordingOAuthHttpClient::with_responses(responses);
        let mut state = super::OAuthState::new_with_oauth_http_client(
            "https://mcp.example.com/mcp",
            Arc::new(client.clone()),
        )
        .await
        .unwrap();

        let request = AuthorizationRequest::new("http://localhost:8080/callback")
            .with_client_name("test-client")
            .with_scopes(["read"]);
        state.start_authorization(request).await.unwrap();

        let auth_url = state.get_authorization_url().await.unwrap();
        let query = auth_url_query(&auth_url);
        assert_eq!(query.get("client_id").unwrap(), "dcr-client");
        assert!(matches!(state, super::OAuthState::Session(_)));
    }

    #[tokio::test]
    async fn dcr_registration_uses_requested_application_type() {
        let mut responses = preregistered_discovery_responses();
        responses.push(http_response(
            201,
            serde_json::json!({
                "client_id": "dcr-client",
                "redirect_uris": ["http://localhost:8080/callback"]
            }),
        ));
        let client = RecordingOAuthHttpClient::with_responses(responses);
        let mut state = super::OAuthState::new_with_oauth_http_client(
            "https://mcp.example.com/mcp",
            Arc::new(client.clone()),
        )
        .await
        .unwrap();

        let request = AuthorizationRequest::new("http://localhost:8080/callback")
            .with_client_name("test-client")
            .with_application_type("web")
            .with_scopes(["read"]);
        state.start_authorization(request).await.unwrap();

        // SEP-837: the requested application_type must be sent in the DCR request
        let requests = client.requests();
        let registration = requests
            .iter()
            .find(|request| request.uri.contains("/register"))
            .expect("registration endpoint should be called");
        let body: serde_json::Value = serde_json::from_slice(&registration.body).unwrap();
        assert_eq!(body.get("application_type").unwrap(), "web");
    }

    #[tokio::test]
    async fn cimd_rejects_non_https_client_metadata_url_and_recovers_state() {
        let client = RecordingOAuthHttpClient::with_responses(cimd_discovery_responses());
        let mut state = super::OAuthState::new_with_oauth_http_client(
            "https://mcp.example.com/mcp",
            Arc::new(client.clone()),
        )
        .await
        .unwrap();

        let request = AuthorizationRequest::new("http://localhost:8080/callback")
            .with_client_metadata_url("http://client.example.com/client-metadata.json")
            .with_scopes(["read"]);
        let err = state.start_authorization(request).await.unwrap_err();
        assert!(matches!(err, AuthError::RegistrationFailed(_)), "{err:?}");
        assert!(
            matches!(state, super::OAuthState::Unauthorized(_)),
            "state should return to Unauthorized after a registration failure"
        );
    }

    #[rstest]
    #[case::userinfo("https://app:secret@client.example.com/client-metadata.json")]
    #[case::username_only("https://app@client.example.com/client-metadata.json")]
    #[case::empty_userinfo("https://@client.example.com/client-metadata.json")]
    #[case::fragment("https://client.example.com/client-metadata.json#app")]
    #[case::empty_fragment("https://client.example.com/client-metadata.json#")]
    #[case::single_dot_segment("https://client.example.com/clients/./client-metadata.json")]
    #[case::double_dot_segment("https://client.example.com/clients/../client-metadata.json")]
    #[case::encoded_dot_segment("https://client.example.com/clients/%2E%2e/client-metadata.json")]
    #[tokio::test]
    async fn cimd_rejects_client_metadata_url_with_parts_cimd_forbids(
        #[case] client_metadata_url: &str,
    ) {
        let client = RecordingOAuthHttpClient::with_responses(cimd_discovery_responses());
        let mut state = super::OAuthState::new_with_oauth_http_client(
            "https://mcp.example.com/mcp",
            Arc::new(client.clone()),
        )
        .await
        .unwrap();

        let request = AuthorizationRequest::new("http://localhost:8080/callback")
            .with_client_metadata_url(client_metadata_url)
            .with_scopes(["read"]);
        let err = state.start_authorization(request).await.unwrap_err();
        assert!(matches!(err, AuthError::RegistrationFailed(_)), "{err:?}");
        assert!(
            !err.to_string().contains("secret"),
            "the error should not repeat the URL's password: {err}"
        );
        assert!(
            matches!(state, super::OAuthState::Unauthorized(_)),
            "state should return to Unauthorized after a registration failure"
        );
    }

    #[test]
    fn test_is_client_id_metadata_url_scenarios() {
        for url in [
            "https://client.example.com/client-metadata.json",
            "https://client.example.com:8443/apps/client.json",
            "https://client.example.com/client.json?version=1",
            "https://client.example.com/a.b/..c/.well-known/client.json",
            "https://client.example.com/...",
            "https://client.example.com/clients/foo%2ebar",
            "https://client.example.com/@app/client.json?owner=a@b.example",
            "https://client.example.com/client%20metadata.json",
            // valid as written, though parsing lowercases the scheme and host
            // and drops the default port
            "https://CLIENT.example.com/client.json",
            "https://client.example.com:443/client.json",
            "HTTPS://client.example.com/client.json",
        ] {
            assert!(is_client_id_metadata_url(url), "{url} should be accepted");
        }
        for url in [
            "http://client.example.com/client-metadata.json",
            "https://client.example.com/",
            "https://app:secret@client.example.com/client.json",
            "https://app@client.example.com/client.json",
            "https://:secret@client.example.com/client.json",
            "https://@client.example.com/client.json",
            "https:/@client.example.com/client.json",
            "https://client.example.com/client.json#app",
            "https://client.example.com/client.json#",
            "https://client.example.com/clients/./client.json",
            "https://client.example.com/clients/../client.json",
            "https://client.example.com/clients/%2E%2e/client.json",
            "https://client.example.com/clients/.%2E/client.json",
            "https://client.example.com/clients/%2e/client.json",
            "https://client.example.com/clients\\..\\client.json",
            "https://client.example.com/client.json/..",
            "https://client.example.com/clients%2f..%2fclient.json",
            "https://client.example.com/clients%5C..%5Cclient.json",
            "https:///client.example.com/client.json",
            " https://client.example.com/client.json",
            // rejected for the whitespace itself: URL parsing strips it, which would
            // otherwise turn these into dot segments the raw check cannot see
            "https://client.example.com/clients/.\t./client.json",
            "https://client.example.com/clients/sub/.. ",
        ] {
            assert!(!is_client_id_metadata_url(url), "{url} should be rejected");
        }
    }

    #[tokio::test]
    async fn dcr_recovers_unauthorized_state_after_registration_failure() {
        // discovery succeeds, but the registration endpoint rejects the request
        let mut responses = preregistered_discovery_responses();
        responses.push(http_response(
            400,
            serde_json::json!({"error": "invalid_client_metadata"}),
        ));
        let client = RecordingOAuthHttpClient::with_responses(responses);
        let mut state = super::OAuthState::new_with_oauth_http_client(
            "https://mcp.example.com/mcp",
            Arc::new(client.clone()),
        )
        .await
        .unwrap();

        let request = AuthorizationRequest::new("http://localhost:8080/callback")
            .with_client_name("test-client")
            .with_scopes(["read"]);
        let err = state
            .start_authorization(request.clone())
            .await
            .unwrap_err();
        assert!(matches!(err, AuthError::RegistrationFailed(_)), "{err:?}");
        assert!(
            matches!(state, super::OAuthState::Unauthorized(_)),
            "state should return to Unauthorized after a registration failure"
        );

        // retrying with the same state succeeds once the server accepts
        // registration (discovery runs again on retry)
        {
            let mut responses = client.responses.lock().unwrap();
            responses.extend(preregistered_discovery_responses());
            responses.push_back(http_response(
                201,
                serde_json::json!({
                    "client_id": "dcr-client",
                    "redirect_uris": ["http://localhost:8080/callback"]
                }),
            ));
        }
        state.start_authorization(request).await.unwrap();
        assert!(matches!(state, super::OAuthState::Session(_)));
    }

    #[tokio::test]
    async fn discovery_get_follows_same_origin_redirects() {
        let client = RecordingOAuthHttpClient::with_responses(vec![
            redirect_response("/redirected"),
            http_response(200, serde_json::json!({})),
        ]);
        let manager = AuthorizationManager::new_with_oauth_http_client(
            "https://mcp.example.com/mcp",
            Arc::new(client.clone()),
        )
        .await
        .unwrap();

        let response = manager
            .discovery_get(&Url::parse("https://mcp.example.com/start").unwrap())
            .await
            .unwrap();
        let requests = client.requests();

        assert_eq!(
            (
                response.status(),
                requests
                    .iter()
                    .map(|request| request.uri.as_str())
                    .collect::<Vec<_>>()
            ),
            (
                oauth2::http::StatusCode::OK,
                vec![
                    "https://mcp.example.com/start",
                    "https://mcp.example.com/redirected"
                ]
            )
        );
    }

    #[tokio::test]
    async fn discovery_get_rejects_cross_origin_redirects() {
        let client = RecordingOAuthHttpClient::with_responses(vec![redirect_response(
            "http://169.254.169.254/",
        )]);
        let manager = AuthorizationManager::new_with_oauth_http_client(
            "https://mcp.example.com/mcp",
            Arc::new(client.clone()),
        )
        .await
        .unwrap();

        let err = manager
            .discovery_get(&Url::parse("https://mcp.example.com/start").unwrap())
            .await
            .unwrap_err();

        assert_eq!(
            (
                err.to_string().contains("non-same-origin"),
                client.requests().len()
            ),
            (true, 1)
        );
    }

    #[test]
    fn metadata_url_checks_bracketed_ipv6_literals() {
        let allowed = |base: &str, url: &str| {
            AuthorizationManager::is_allowed_metadata_url(
                &Url::parse(base).unwrap(),
                &Url::parse(url).unwrap(),
                false,
            )
        };

        for url in [
            "http://[::1]:8080/",
            "http://[::ffff:127.0.0.1]:8080/",
            "http://[fe80::1]/",
        ] {
            assert!(
                !allowed("https://mcp.example.com/mcp", url),
                "{url} was allowed"
            );
        }
        assert!(allowed("http://[::1]:3000/mcp", "http://[::1]:8080/"));
    }

    #[test]
    fn metadata_url_allows_private_literals_only_when_opted_in() {
        let allowed = |url: &str, allow_private: bool| {
            AuthorizationManager::is_allowed_metadata_url(
                &Url::parse("https://mcp.corp/mcp").unwrap(),
                &Url::parse(url).unwrap(),
                allow_private,
            )
        };

        assert!(!allowed("https://10.0.0.9/", false));
        assert!(allowed("https://10.0.0.9/", true));
        assert!(!allowed("https://169.254.169.254/", true));
        assert!(!allowed("https://127.0.0.1/", true));
    }

    #[tokio::test]
    async fn protected_resource_metadata_rejects_private_authorization_server_urls() {
        let challenge = oauth2::http::Response::builder()
            .status(401)
            .header(
                "www-authenticate",
                r#"Bearer resource_metadata="https://mcp.example.com/.well-known/oauth-protected-resource""#,
            )
            .body(Vec::new())
            .unwrap();
        let client = RecordingOAuthHttpClient::with_responses(vec![
            challenge,
            http_response(
                200,
                serde_json::json!({
                    "resource": "https://mcp.example.com/mcp",
                    "authorization_servers": [
                        "http://169.254.169.254/latest/meta-data/",
                        "http://127.0.0.1:8080/tenant1",
                        "https://auth.example.com"
                    ]
                }),
            ),
            http_response(
                200,
                serde_json::json!({
                    "issuer": "https://auth.example.com",
                    "authorization_endpoint": "https://auth.example.com/authorize",
                    "token_endpoint": "https://auth.example.com/token"
                }),
            ),
        ]);
        let manager = AuthorizationManager::new_with_oauth_http_client(
            "https://mcp.example.com/mcp",
            Arc::new(client.clone()),
        )
        .await
        .unwrap();

        let metadata = manager.resolve_metadata().await.unwrap().metadata;
        let requests = client.requests();

        assert_eq!(
            (
                metadata.token_endpoint.as_str(),
                requests
                    .iter()
                    .map(|request| request.uri.as_str())
                    .collect::<Vec<_>>()
            ),
            (
                "https://auth.example.com/token",
                vec![
                    "https://mcp.example.com/mcp",
                    "https://mcp.example.com/.well-known/oauth-protected-resource",
                    "https://auth.example.com/.well-known/oauth-authorization-server"
                ]
            )
        );
    }

    #[rstest]
    #[case::ula_default_port("https://[fc00::1]:443", "https://[fc00::1]", false, true)]
    #[case::ula_custom_port("https://[fd00::1]:8443", "https://[fd00::1]:8443", false, true)]
    #[case::other_host("https://[fd00::1]", "https://[fd00::2]", false, false)]
    #[case::other_port("https://[fd00::1]", "https://[fd00::1]:8443", false, false)]
    #[case::other_scheme("https://[fd00::1]", "http://[fd00::1]", false, false)]
    #[case::named_resource("https://mcp.example.com", "https://[fd00::1]", false, false)]
    #[case::private_ipv4("https://10.0.0.1", "https://10.0.0.1", false, true)]
    #[case::cgnat("https://100.64.0.1", "https://100.64.0.1", false, true)]
    #[case::mapped_ipv4("https://[::ffff:a00:1]", "https://[::ffff:a00:1]", false, true)]
    #[case::nat64("https://[64:ff9b::a00:1]", "https://[64:ff9b::a00:1]", false, true)]
    #[case::http_ula("http://[fd00::1]", "http://[fd00::1]", false, false)]
    #[case::http_private_ipv4("http://10.0.0.1", "http://10.0.0.1", false, false)]
    #[case::link_local("https://[fe80::1]", "https://[fe80::1]", false, false)]
    #[case::reserved_ipv4("https://198.18.0.1", "https://198.18.0.1", false, false)]
    #[case::explicit_opt_in("https://mcp.example.com", "https://[fd00::1]", true, true)]
    #[tokio::test]
    async fn private_issuer_discovery(
        #[case] resource_origin: &str,
        #[case] candidate: &str,
        #[case] opt_in: bool,
        #[case] candidate_allowed: bool,
    ) {
        let resource = Url::parse(resource_origin).unwrap().join("/mcp").unwrap();
        let metadata_url = "https://metadata.example.com/prm";
        let fallback = "https://auth.example.com";
        let expected = if candidate_allowed {
            candidate
        } else {
            fallback
        };
        let client = RecordingOAuthHttpClient::with_responses(vec![
            challenge_response(&format!(r#"Bearer resource_metadata="{metadata_url}""#)),
            http_response(
                200,
                serde_json::json!({
                    "resource": resource.as_str(),
                    "authorization_servers": [candidate, fallback],
                }),
            ),
            http_response(
                200,
                serde_json::json!({
                    "issuer": expected,
                    "authorization_endpoint": format!("{expected}/authorize"),
                    "token_endpoint": format!("{expected}/token"),
                }),
            ),
        ]);
        let mut manager = AuthorizationManager::new_with_oauth_http_client(
            resource.as_str(),
            Arc::new(client.clone()),
        )
        .await
        .unwrap();
        manager.allow_private_metadata_addresses = opt_in;

        let metadata = manager.resolve_metadata().await.unwrap().metadata;
        assert_eq!(metadata.issuer.as_deref(), Some(expected));
        assert_eq!(
            client
                .requests()
                .into_iter()
                .map(|r| r.uri)
                .collect::<Vec<_>>(),
            [
                resource.to_string(),
                metadata_url.to_string(),
                format!("{expected}/.well-known/oauth-authorization-server")
            ],
        );
    }

    #[tokio::test]
    async fn allows_loopback_authorization_server_when_resource_is_loopback() {
        let challenge = oauth2::http::Response::builder()
            .status(401)
            .header(
                "www-authenticate",
                r#"Bearer resource_metadata="http://localhost/custom-metadata.json""#,
            )
            .body(Vec::new())
            .unwrap();
        let client = RecordingOAuthHttpClient::with_responses(vec![
            challenge,
            http_response(
                200,
                serde_json::json!({
                    "resource": "http://localhost/mcp",
                    "authorization_servers": ["http://127.0.0.1:8080/tenant1"]
                }),
            ),
            http_response(
                200,
                serde_json::json!({
                    "issuer": "http://127.0.0.1:8080/tenant1",
                    "authorization_endpoint": "http://127.0.0.1:8080/tenant1/authorize",
                    "token_endpoint": "http://127.0.0.1:8080/tenant1/token"
                }),
            ),
        ]);
        let manager = AuthorizationManager::new_with_oauth_http_client(
            "http://localhost/mcp",
            Arc::new(client.clone()),
        )
        .await
        .unwrap();

        let metadata = manager.resolve_metadata().await.unwrap().metadata;

        assert_eq!(
            (
                metadata.issuer.as_deref(),
                client
                    .requests()
                    .iter()
                    .map(|request| request.uri.as_str())
                    .collect::<Vec<_>>(),
            ),
            (
                Some("http://127.0.0.1:8080/tenant1"),
                vec![
                    "http://localhost/mcp",
                    "http://localhost/custom-metadata.json",
                    "http://127.0.0.1:8080/.well-known/oauth-authorization-server/tenant1",
                ],
            )
        );
    }

    #[tokio::test]
    async fn protected_resource_discovery_rejects_mismatched_resource() {
        let challenge = oauth2::http::Response::builder()
            .status(401)
            .header(
                "www-authenticate",
                r#"Bearer resource_metadata="https://mcp.example.com/.well-known/oauth-protected-resource""#,
            )
            .body(Vec::new())
            .unwrap();
        let client = RecordingOAuthHttpClient::with_responses(vec![
            challenge,
            http_response(
                200,
                serde_json::json!({
                    "resource": "https://real.example.com/mcp",
                    "authorization_servers": ["https://auth.example.com"]
                }),
            ),
        ]);
        let manager = AuthorizationManager::new_with_oauth_http_client(
            "https://mcp.example.com/mcp",
            Arc::new(client.clone()),
        )
        .await
        .unwrap();

        let error = manager.resolve_metadata().await.unwrap_err();

        assert_eq!(
            error.to_string(),
            "Protected resource metadata at https://mcp.example.com/.well-known/oauth-protected-resource is unusable: Protected resource metadata resource mismatch: reference 'https://mcp.example.com/mcp', permitted 'https://real.example.com/mcp'"
        );
        assert!(
            matches!(
                &error,
                AuthError::ProtectedResourceMetadataInvalid {
                    url,
                    reason
                } if url.as_str() == "https://mcp.example.com/.well-known/oauth-protected-resource"
                    && matches!(
                        reason.as_ref(),
                        ProtectedResourceMetadataInvalidReason::ResourceMismatch {
                            reference,
                            permitted
                        } if reference.as_str() == "https://mcp.example.com/mcp"
                            && permitted.as_str() == "https://real.example.com/mcp"
                    )
            ),
            "expected structured resource mismatch metadata error, got: {error:?}"
        );
        assert_eq!(client.requests().len(), 2);
    }

    #[tokio::test]
    async fn protected_resource_discovery_rejects_missing_resource() {
        let challenge = oauth2::http::Response::builder()
            .status(401)
            .header(
                "www-authenticate",
                r#"Bearer resource_metadata="https://mcp.example.com/.well-known/oauth-protected-resource""#,
            )
            .body(Vec::new())
            .unwrap();
        let client = RecordingOAuthHttpClient::with_responses(vec![
            challenge,
            http_response(
                200,
                serde_json::json!({
                    "authorization_servers": ["https://auth.example.com"]
                }),
            ),
        ]);
        let manager = AuthorizationManager::new_with_oauth_http_client(
            "https://mcp.example.com/mcp",
            Arc::new(client.clone()),
        )
        .await
        .unwrap();

        let error = manager.resolve_metadata().await.unwrap_err();

        assert_eq!(
            error.to_string(),
            "Protected resource metadata at https://mcp.example.com/.well-known/oauth-protected-resource is unusable: Protected resource metadata missing required resource field"
        );
        assert!(
            matches!(
                &error,
                AuthError::ProtectedResourceMetadataInvalid {
                    url,
                    reason
                } if url.as_str() == "https://mcp.example.com/.well-known/oauth-protected-resource"
                    && matches!(reason.as_ref(), ProtectedResourceMetadataInvalidReason::MissingResource)
            ),
            "expected structured missing resource metadata error, got: {error:?}"
        );
        assert_eq!(client.requests().len(), 2);
    }

    #[tokio::test]
    async fn protected_resource_discovery_rejects_resource_that_is_not_a_url() {
        let manager = AuthorizationManager::new_with_oauth_http_client(
            "https://mcp.example.com/mcp",
            Arc::new(RecordingOAuthHttpClient::default()),
        )
        .await
        .unwrap();
        let metadata_url =
            Url::parse("https://mcp.example.com/.well-known/oauth-protected-resource").unwrap();
        let body = serde_json::to_vec(&serde_json::json!({
            "resource": "not a URL",
            "authorization_servers": ["https://auth.example.com"]
        }))
        .unwrap();

        let error = manager
            .read_resource_metadata(&metadata_url, &body, ResourceMetadataUrlOrigin::Advertised)
            .unwrap_err();

        assert_eq!(
            error.to_string(),
            "Protected resource metadata at https://mcp.example.com/.well-known/oauth-protected-resource is unusable: Protected resource metadata resource field is not a valid URL: not a URL"
        );
        assert!(matches!(
            &error,
            AuthError::ProtectedResourceMetadataInvalid {
                url,
                reason
            } if url == &metadata_url && matches!(
                reason.as_ref(),
                ProtectedResourceMetadataInvalidReason::ResourceNotAUrl { resource }
                    if resource == "not a URL"
            )
        ));
    }

    #[tokio::test]
    async fn protected_resource_discovery_rejects_resource_with_fragment() {
        let manager = AuthorizationManager::new_with_oauth_http_client(
            "https://mcp.example.com/mcp",
            Arc::new(RecordingOAuthHttpClient::default()),
        )
        .await
        .unwrap();
        let metadata_url =
            Url::parse("https://mcp.example.com/.well-known/oauth-protected-resource").unwrap();
        let resource = "https://mcp.example.com/mcp#fragment";
        let body = serde_json::to_vec(&serde_json::json!({
            "resource": resource,
            "authorization_servers": ["https://auth.example.com"]
        }))
        .unwrap();

        let error = manager
            .read_resource_metadata(&metadata_url, &body, ResourceMetadataUrlOrigin::Advertised)
            .unwrap_err();

        assert_eq!(
            error.to_string(),
            "Protected resource metadata at https://mcp.example.com/.well-known/oauth-protected-resource is unusable: Protected resource metadata resource does not permit fragment in URL as specified by RFC 8707"
        );
        assert!(matches!(
            &error,
            AuthError::ProtectedResourceMetadataInvalid {
                url,
                reason
            } if url == &metadata_url && matches!(
                reason.as_ref(),
                ProtectedResourceMetadataInvalidReason::ResourceHasFragment { resource: actual }
                    if actual.as_str() == resource
            )
        ));
    }

    #[test]
    fn resource_identifier_matching_allows_matching_host_or_parent_path() {
        assert!(AuthorizationManager::is_resource_identifier_valid(
            &Url::parse("https://mcp.example.com/").unwrap(),
            &Url::parse("https://mcp.example.com").unwrap()
        ));
        assert!(AuthorizationManager::is_resource_identifier_valid(
            &Url::parse("https://mcp.example.com").unwrap(),
            &Url::parse("https://mcp.example.com/").unwrap()
        ));
        assert!(AuthorizationManager::is_resource_identifier_valid(
            &Url::parse("https://mcp.example.com/mcp").unwrap(),
            &Url::parse("https://mcp.example.com").unwrap()
        ));
        assert!(AuthorizationManager::is_resource_identifier_valid(
            &Url::parse("https://mcp.example.com/mcp/tools").unwrap(),
            &Url::parse("https://mcp.example.com/mcp").unwrap()
        ));
        assert!(AuthorizationManager::is_resource_identifier_valid(
            &Url::parse("https://mcp.example.com/mcp?query=param").unwrap(),
            &Url::parse("https://mcp.example.com/mcp?query=param").unwrap()
        ));
        assert!(AuthorizationManager::is_resource_identifier_valid(
            &Url::parse("https://mcp.example.com/mcp?oauth=initialize").unwrap(),
            &Url::parse("https://mcp.example.com/mcp").unwrap()
        ));
        assert!(AuthorizationManager::is_resource_identifier_valid(
            &Url::parse("https://mcp.example.com/mcp").unwrap(),
            &Url::parse("https://mcp.example.com/mcp?query=value1").unwrap()
        ));
        assert!(AuthorizationManager::is_resource_identifier_valid(
            &Url::parse("https://mcp.example.com/mcp?query=value1").unwrap(),
            &Url::parse("https://mcp.example.com/mcp?query=value2").unwrap()
        ));
        assert!(AuthorizationManager::is_resource_identifier_valid(
            &Url::parse("https://mcp.example.com/mcp/tools?oauth=initialize").unwrap(),
            &Url::parse("https://mcp.example.com/mcp?query=value1").unwrap()
        ));

        assert!(!AuthorizationManager::is_resource_identifier_valid(
            &Url::parse("https://mcp.example.com/mcp").unwrap(),
            &Url::parse("https://mcp.example.com/mcp/").unwrap()
        ));
        assert!(!AuthorizationManager::is_resource_identifier_valid(
            &Url::parse("https://mcp.example.com/mcp-tools").unwrap(),
            &Url::parse("https://mcp.example.com/mcp").unwrap()
        ));
        assert!(!AuthorizationManager::is_resource_identifier_valid(
            &Url::parse("https://mcp.example.com/mcp").unwrap(),
            &Url::parse("https://mcp.example.com/mcp-tools").unwrap()
        ));
        assert!(!AuthorizationManager::is_resource_identifier_valid(
            &Url::parse("https://mcp.example.com/mcp").unwrap(),
            &Url::parse("https://mcp.example.com/mcp/tools").unwrap()
        ));
        assert!(!AuthorizationManager::is_resource_identifier_valid(
            &Url::parse("https://mcp.example.com/mcp").unwrap(),
            &Url::parse("https://real.example.com/mcp").unwrap()
        ));
        assert!(!AuthorizationManager::is_resource_identifier_valid(
            &Url::parse("https://mcp.example.com/mcp-tools?oauth=initialize").unwrap(),
            &Url::parse("https://mcp.example.com/mcp?query=value1").unwrap()
        ));
        assert!(!AuthorizationManager::is_resource_identifier_valid(
            &Url::parse("https://mcp.example.com/mcp?oauth=initialize").unwrap(),
            &Url::parse("https://real.example.com/mcp?oauth=initialize").unwrap()
        ));
    }

    #[tokio::test]
    async fn custom_http_client_handles_registration_exchange_and_refresh() {
        let client = RecordingOAuthHttpClient::with_responses(vec![
            http_response(
                201,
                serde_json::json!({
                    "client_id": "test-client",
                    "redirect_uris": ["http://localhost/callback"]
                }),
            ),
            http_response(
                200,
                serde_json::json!({
                    "access_token": "access-1",
                    "token_type": "bearer",
                    "refresh_token": "refresh-1",
                    "expires_in": 3600
                }),
            ),
            http_response(
                200,
                serde_json::json!({
                    "access_token": "access-2",
                    "token_type": "bearer",
                    "refresh_token": "refresh-2",
                    "expires_in": 3600
                }),
            ),
        ]);
        let mut manager = AuthorizationManager::new_with_oauth_http_client(
            "https://mcp.example.com/mcp",
            Arc::new(client.clone()),
        )
        .await
        .unwrap();
        manager.set_metadata(AuthorizationMetadata {
            authorization_endpoint: "https://auth.example.com/authorize".to_string(),
            token_endpoint: "https://auth.example.com/token".to_string(),
            registration_endpoint: Some("https://auth.example.com/register".to_string()),
            response_types_supported: Some(vec!["code".to_string()]),
            ..Default::default()
        });
        manager
            .register_client(
                "Codex",
                "http://localhost/callback",
                &["profile", "offline_access"],
            )
            .await
            .unwrap();
        let authorization_url = manager
            .get_authorization_url(&["profile", "offline_access"])
            .await
            .unwrap();
        let state = Url::parse(&authorization_url)
            .unwrap()
            .query_pairs()
            .find(|(name, _)| name == "state")
            .unwrap()
            .1
            .into_owned();

        manager
            .exchange_code_for_token("authorization-code", &state)
            .await
            .unwrap();
        manager.refresh_token().await.unwrap();

        let requests = client.requests();
        let registration: serde_json::Value = serde_json::from_slice(&requests[0].body).unwrap();
        assert_eq!(registration["scope"], "profile offline_access");
        assert_eq!(
            requests
                .iter()
                .map(|request| request.uri.as_str())
                .collect::<Vec<_>>(),
            vec![
                "https://auth.example.com/register",
                "https://auth.example.com/token",
                "https://auth.example.com/token",
            ]
        );
        assert_eq!(
            requests
                .iter()
                .map(|request| request.redirect_policy)
                .collect::<Vec<_>>(),
            vec![
                OAuthHttpRedirectPolicy::Follow,
                OAuthHttpRedirectPolicy::Stop,
                OAuthHttpRedirectPolicy::Stop,
            ]
        );
    }

    #[tokio::test]
    async fn registration_rejects_an_empty_client_id() {
        let client = RecordingOAuthHttpClient::with_responses(vec![http_response(
            201,
            serde_json::json!({
                "client_id": "",
                "redirect_uris": ["http://localhost/callback"]
            }),
        )]);
        let mut manager = AuthorizationManager::new_with_oauth_http_client(
            "https://mcp.example.com/mcp",
            Arc::new(client.clone()),
        )
        .await
        .unwrap();
        manager.set_metadata(AuthorizationMetadata {
            authorization_endpoint: "https://auth.example.com/authorize".to_string(),
            token_endpoint: "https://auth.example.com/token".to_string(),
            registration_endpoint: Some("https://auth.example.com/register".to_string()),
            response_types_supported: Some(vec!["code".to_string()]),
            ..Default::default()
        });

        let err = manager
            .register_client("Codex", "http://localhost/callback", &["profile"])
            .await
            .unwrap_err();
        assert!(matches!(err, AuthError::RegistrationFailed(_)), "{err:?}");
        assert!(
            manager.get_authorization_url(&["profile"]).await.is_err(),
            "the manager must not be configured with the unusable client id"
        );
    }

    // -- url helpers --

    #[test]
    fn test_is_https_url_scenarios() {
        assert!(is_https_url("https://example.com/client-metadata.json"));
        assert!(is_https_url("https://example.com/metadata?version=1"));
        assert!(!is_https_url("https://example.com"));
        assert!(!is_https_url("https://example.com/"));
        assert!(!is_https_url("https://"));
        assert!(!is_https_url("http://example.com/metadata"));
        assert!(!is_https_url("not a url"));
        assert!(!is_https_url(""));
        assert!(!is_https_url("javascript:alert(1)"));
        assert!(!is_https_url("data:text/html,<script>alert(1)</script>"));
    }

    // -- well-known path generation --

    #[test]
    fn well_known_paths_root() {
        let paths = AuthorizationManager::well_known_paths("/", "oauth-authorization-server");
        assert_eq!(
            paths,
            vec!["/.well-known/oauth-authorization-server".to_string()]
        );
    }

    #[test]
    fn well_known_paths_with_suffix() {
        let paths = AuthorizationManager::well_known_paths("/mcp", "oauth-authorization-server");
        assert_eq!(
            paths,
            vec![
                "/.well-known/oauth-authorization-server/mcp".to_string(),
                "/mcp/.well-known/oauth-authorization-server".to_string(),
                "/.well-known/oauth-authorization-server".to_string(),
            ]
        );
    }

    #[test]
    fn well_known_paths_trailing_slash() {
        let paths =
            AuthorizationManager::well_known_paths("/v1/mcp/", "oauth-authorization-server");
        assert_eq!(
            paths,
            vec![
                "/.well-known/oauth-authorization-server/v1/mcp".to_string(),
                "/v1/mcp/.well-known/oauth-authorization-server".to_string(),
                "/.well-known/oauth-authorization-server".to_string(),
            ]
        );
    }

    #[test]
    fn test_protected_resource_metadata_paths() {
        let paths =
            AuthorizationManager::well_known_paths("/mcp/example", "oauth-protected-resource");
        assert!(paths.contains(&"/.well-known/oauth-protected-resource/mcp/example".to_string()));
        assert!(paths.contains(&"/.well-known/oauth-protected-resource".to_string()));
    }

    // -- discovery url generation --

    #[test]
    fn generate_discovery_urls() {
        let base_url = Url::parse("https://auth.example.com").unwrap();
        let urls = AuthorizationManager::generate_discovery_urls(&base_url);
        assert_eq!(urls.len(), 2);
        assert_eq!(
            urls[0].as_str(),
            "https://auth.example.com/.well-known/oauth-authorization-server"
        );
        assert_eq!(
            urls[1].as_str(),
            "https://auth.example.com/.well-known/openid-configuration"
        );

        let base_url = Url::parse("https://auth.example.com/tenant1").unwrap();
        let urls = AuthorizationManager::generate_discovery_urls(&base_url);
        assert_eq!(urls.len(), 4);
        assert_eq!(
            urls[0].as_str(),
            "https://auth.example.com/.well-known/oauth-authorization-server/tenant1"
        );
        assert_eq!(
            urls[1].as_str(),
            "https://auth.example.com/.well-known/openid-configuration/tenant1"
        );
        assert_eq!(
            urls[2].as_str(),
            "https://auth.example.com/tenant1/.well-known/openid-configuration"
        );
        assert_eq!(
            urls[3].as_str(),
            "https://auth.example.com/.well-known/oauth-authorization-server"
        );

        let base_url = Url::parse("https://auth.example.com/v1/mcp/").unwrap();
        let urls = AuthorizationManager::generate_discovery_urls(&base_url);
        assert_eq!(urls.len(), 4);
        assert_eq!(
            urls[0].as_str(),
            "https://auth.example.com/.well-known/oauth-authorization-server/v1/mcp"
        );
        assert_eq!(
            urls[1].as_str(),
            "https://auth.example.com/.well-known/openid-configuration/v1/mcp"
        );
        assert_eq!(
            urls[2].as_str(),
            "https://auth.example.com/v1/mcp/.well-known/openid-configuration"
        );
        assert_eq!(
            urls[3].as_str(),
            "https://auth.example.com/.well-known/oauth-authorization-server"
        );

        let base_url = Url::parse("https://auth.example.com/tenant1/subtenant").unwrap();
        let urls = AuthorizationManager::generate_discovery_urls(&base_url);
        assert_eq!(urls.len(), 4);
        assert_eq!(
            urls[0].as_str(),
            "https://auth.example.com/.well-known/oauth-authorization-server/tenant1/subtenant"
        );
        assert_eq!(
            urls[1].as_str(),
            "https://auth.example.com/.well-known/openid-configuration/tenant1/subtenant"
        );
        assert_eq!(
            urls[2].as_str(),
            "https://auth.example.com/tenant1/subtenant/.well-known/openid-configuration"
        );
        assert_eq!(
            urls[3].as_str(),
            "https://auth.example.com/.well-known/oauth-authorization-server"
        );
    }

    #[test]
    fn test_discovery_urls_with_path_suffix() {
        let base_url = Url::parse("https://mcp.example.com/mcp").unwrap();
        let urls = AuthorizationManager::generate_discovery_urls(&base_url);

        let canonical_oauth_fallback =
            "https://mcp.example.com/.well-known/oauth-authorization-server";

        assert!(
            urls.iter().any(|u| u.as_str() == canonical_oauth_fallback),
            "Expected discovery URLs to include canonical OAuth fallback '{}', but got: {:?}",
            canonical_oauth_fallback,
            urls.iter().map(|u| u.as_str()).collect::<Vec<_>>()
        );
    }

    // -- header value parsing --

    #[rstest]
    #[case::quoted_string(r#""example", realm="foo""#, "example", r#""example""#)]
    #[case::escaped_quotes_and_whitespace(
        r#"   "a\"b\\c" ,next=value"#,
        r#"a"b\c"#,
        r#"   "a\"b\\c""#
    )]
    #[case::token_values("  token,next", "token", "  token")]
    #[case::semicolon_separated_tokens(
        r#"  https://example.com/meta; error="invalid_token""#,
        "https://example.com/meta",
        "  https://example.com/meta"
    )]
    #[case::semicolon_after_quoted_value(
        r#"  "https://example.com/meta"; error="invalid_token""#,
        "https://example.com/meta",
        r#"  "https://example.com/meta""#
    )]
    fn parse_auth_param_value_handles_supported_values(
        #[case] fragment: &str,
        #[case] expected_value: &str,
        #[case] expected_consumed_prefix: &str,
    ) {
        let (value, consumed) = AuthorizationManager::parse_next_header_value(fragment).unwrap();

        assert_eq!(
            (value.as_str(), &fragment[..consumed]),
            (expected_value, expected_consumed_prefix)
        );
    }

    #[test]
    fn parse_auth_param_value_returns_none_for_unterminated_quotes() {
        let fragment = r#""unterminated,value"#;
        assert!(AuthorizationManager::parse_next_header_value(fragment).is_none());
    }

    // -- www-authenticate param extraction --

    #[test]
    fn parses_resource_metadata_parameter() {
        let header = r#"Bearer error="invalid_request", error_description="missing token", resource_metadata="https://example.com/.well-known/oauth-protected-resource/api""#;
        let base = Url::parse("https://example.com/api").unwrap();
        let params = AuthorizationManager::extract_www_authenticate_params(header, &base, false);
        assert_eq!(
            params.resource_metadata_url.unwrap().as_str(),
            "https://example.com/.well-known/oauth-protected-resource/api"
        );
    }

    #[test]
    fn parses_relative_resource_metadata_parameter() {
        let header = r#"Bearer error="invalid_request", resource_metadata="/.well-known/oauth-protected-resource/api""#;
        let base = Url::parse("https://example.com/api").unwrap();
        let params = AuthorizationManager::extract_www_authenticate_params(header, &base, false);
        assert_eq!(
            params.resource_metadata_url.unwrap().as_str(),
            "https://example.com/.well-known/oauth-protected-resource/api"
        );
    }

    #[test]
    fn parses_cross_origin_resource_metadata_parameter() {
        let header = r#"Bearer resource_metadata="https://prm.example.net/.well-known/oauth-protected-resource/api""#;
        let base = Url::parse("https://example.com/api").unwrap();
        let params = AuthorizationManager::extract_www_authenticate_params(header, &base, false);
        assert_eq!(
            params.resource_metadata_url.unwrap().as_str(),
            "https://prm.example.net/.well-known/oauth-protected-resource/api"
        );
    }

    #[rstest]
    #[case::cloud_metadata("https://169.254.169.254/latest/meta-data/")]
    #[case::private_network("https://10.0.0.1/.well-known/oauth-protected-resource")]
    #[case::loopback("https://127.0.0.1/.well-known/oauth-protected-resource")]
    #[case::localhost("https://localhost/.well-known/oauth-protected-resource")]
    fn rejects_disallowed_host_resource_metadata_parameter(#[case] resource_metadata: &str) {
        let header = format!(r#"Bearer resource_metadata="{resource_metadata}", scope="read""#);
        let base = Url::parse("https://example.com/api").unwrap();
        let params = AuthorizationManager::extract_www_authenticate_params(&header, &base, false);

        assert_eq!(
            (params.resource_metadata_url, params.scope.as_deref()),
            (None, Some("read"))
        );
    }

    #[test]
    fn keeps_same_origin_resource_metadata_parameter_for_private_resource() {
        let header = r#"Bearer resource_metadata="/custom/prm.json""#;
        let base = Url::parse("https://10.0.0.1/mcp").unwrap();
        let params = AuthorizationManager::extract_www_authenticate_params(header, &base, false);

        assert_eq!(
            params.resource_metadata_url.unwrap().as_str(),
            "https://10.0.0.1/custom/prm.json"
        );
    }

    #[rstest]
    #[case::default_policy(false, None)]
    #[case::private_addresses_allowed(true, Some("https://10.0.0.9/prm.json"))]
    fn cross_origin_private_resource_metadata_parameter_follows_policy(
        #[case] allow_private: bool,
        #[case] expected: Option<&str>,
    ) {
        let header = r#"Bearer resource_metadata="https://10.0.0.9/prm.json""#;
        let base = Url::parse("https://mcp.corp/mcp").unwrap();
        let params =
            AuthorizationManager::extract_www_authenticate_params(header, &base, allow_private);

        assert_eq!(
            params.resource_metadata_url.as_ref().map(Url::as_str),
            expected
        );
    }

    #[test]
    fn rejects_http_resource_metadata_parameter_for_https_resource() {
        let header = r#"Bearer resource_metadata="http://prm.example.net/.well-known/oauth-protected-resource""#;
        let base = Url::parse("https://example.com/api").unwrap();
        let params = AuthorizationManager::extract_www_authenticate_params(header, &base, false);

        assert!(params.resource_metadata_url.is_none());
    }

    #[rstest]
    #[case::https_to_https("https://mcp.example.com/mcp", "https://prm.example.net/prm", true)]
    #[case::https_to_http("https://mcp.example.com/mcp", "http://prm.example.net/prm", false)]
    #[case::http_to_http("http://mcp.example.com/mcp", "http://prm.example.net/prm", true)]
    #[case::http_to_https("http://mcp.example.com/mcp", "https://prm.example.net/prm", true)]
    #[case::https_loopback_to_http_loopback(
        "https://localhost/mcp",
        "http://127.0.0.1:8080/prm",
        false
    )]
    fn resource_metadata_parameter_rejects_https_downgrade(
        #[case] base_url: &str,
        #[case] metadata_url: &str,
        #[case] expected: bool,
    ) {
        let header = format!(r#"Bearer resource_metadata="{metadata_url}""#);
        let base = Url::parse(base_url).unwrap();
        let params = AuthorizationManager::extract_www_authenticate_params(&header, &base, false);

        assert_eq!(params.resource_metadata_url.is_some(), expected);
    }

    #[rstest]
    #[case::public("https://mcp.example.com/mcp", "http://auth.example.net")]
    #[case::loopback("https://localhost/mcp", "http://127.0.0.1:8080")]
    fn metadata_url_allows_http_authorization_server_for_https_resource(
        #[case] base_url: &str,
        #[case] metadata_url: &str,
    ) {
        assert!(AuthorizationManager::is_allowed_metadata_url(
            &Url::parse(base_url).unwrap(),
            &Url::parse(metadata_url).unwrap(),
            false,
        ));
    }

    #[test]
    fn parses_loopback_resource_metadata_parameter_for_loopback_resource() {
        let header = r#"Bearer resource_metadata="http://127.0.0.1:9000/.well-known/oauth-protected-resource""#;
        let base = Url::parse("http://localhost:8080/mcp").unwrap();
        let params = AuthorizationManager::extract_www_authenticate_params(header, &base, false);
        assert_eq!(
            params.resource_metadata_url.unwrap().as_str(),
            "http://127.0.0.1:9000/.well-known/oauth-protected-resource"
        );
    }

    #[test]
    fn rejects_non_http_resource_metadata_parameter() {
        let header = r#"Bearer resource_metadata="file:///etc/passwd""#;
        let base = Url::parse("https://example.com/api").unwrap();
        let params = AuthorizationManager::extract_www_authenticate_params(header, &base, false);

        assert!(params.resource_metadata_url.is_none());
    }

    #[test]
    fn extract_www_authenticate_params_with_all_fields() {
        let header = r#"Bearer error="invalid_token", resource_metadata="https://example.com/.well-known/oauth-protected-resource", scope="read:data write:data", error_description="token expired""#;
        let base = Url::parse("https://example.com/api").unwrap();
        let params = AuthorizationManager::extract_www_authenticate_params(header, &base, false);

        assert_eq!(
            params.resource_metadata_url.unwrap().as_str(),
            "https://example.com/.well-known/oauth-protected-resource"
        );
        assert_eq!(params.scope.unwrap(), "read:data write:data");
        assert_eq!(params.error.unwrap(), "invalid_token");
        assert_eq!(params.error_description.unwrap(), "token expired");
    }

    #[test]
    fn extract_www_authenticate_params_insufficient_scope() {
        let header = r#"Bearer error="insufficient_scope", scope="admin:write", error_description="Additional file write permission required""#;
        let base = Url::parse("https://example.com/api").unwrap();
        let params = AuthorizationManager::extract_www_authenticate_params(header, &base, false);

        assert!(params.resource_metadata_url.is_none());
        assert!(params.is_insufficient_scope());
        assert!(!params.is_invalid_token());
        assert_eq!(params.scope.unwrap(), "admin:write");
        assert_eq!(
            params.error_description.unwrap(),
            "Additional file write permission required"
        );
    }

    #[test]
    fn extract_www_authenticate_params_with_only_resource_metadata() {
        let header = r#"Bearer resource_metadata="/.well-known/oauth-protected-resource""#;
        let base = Url::parse("https://example.com/api").unwrap();
        let params = AuthorizationManager::extract_www_authenticate_params(header, &base, false);

        assert_eq!(
            params.resource_metadata_url.unwrap().as_str(),
            "https://example.com/.well-known/oauth-protected-resource"
        );
        assert!(params.scope.is_none());
    }

    #[test]
    fn extract_www_authenticate_params_bare_bearer() {
        let header = "Bearer";
        let base = Url::parse("https://example.com/api").unwrap();
        let params = AuthorizationManager::extract_www_authenticate_params(header, &base, false);

        assert!(params.resource_metadata_url.is_none());
        assert!(params.scope.is_none());
        assert!(params.error.is_none());
        assert!(params.error_description.is_none());
    }

    #[test]
    fn extract_www_authenticate_params_error_only() {
        let header = r#"Bearer error="invalid_token""#;
        let base = Url::parse("https://example.com/api").unwrap();
        let params = AuthorizationManager::extract_www_authenticate_params(header, &base, false);

        assert!(params.resource_metadata_url.is_none());
        assert!(params.scope.is_none());
        assert!(params.is_invalid_token());
        assert!(!params.is_insufficient_scope());
        assert!(params.error_description.is_none());
    }

    #[test]
    fn extract_www_authenticate_params_with_unquoted_scope() {
        let header = r#"Bearer scope=read:data, error="insufficient_scope""#;
        let base = Url::parse("https://example.com/api").unwrap();
        let params = AuthorizationManager::extract_www_authenticate_params(header, &base, false);

        assert_eq!(params.scope.unwrap(), "read:data");
    }

    // -- stored authorization state --

    #[test]
    fn test_stored_authorization_state_serialization() {
        let pkce = PkceCodeVerifier::new("my-verifier".to_string());
        let csrf = CsrfToken::new("my-csrf".to_string());
        let state = StoredAuthorizationState::new(&pkce, &csrf)
            .with_requested_scopes(vec!["read".to_string(), "write".to_string()]);

        let json = serde_json::to_string(&state).unwrap();
        let deserialized: StoredAuthorizationState = serde_json::from_str(&json).unwrap();

        assert_eq!(deserialized.pkce_verifier, "my-verifier");
        assert_eq!(deserialized.csrf_token, "my-csrf");
        assert_eq!(deserialized.requested_scopes, vec!["read", "write"]);
        assert_eq!(deserialized.expected_issuer, None);
        assert!(!deserialized.require_issuer);
    }

    #[test]
    fn stored_authorization_state_defaults_requested_scopes_when_absent() {
        let json = r#"{"pkce_verifier":"v","csrf_token":"c","created_at":1}"#;
        let state: StoredAuthorizationState = serde_json::from_str(json).unwrap();

        assert!(state.requested_scopes.is_empty());
    }

    #[test]
    fn stored_authorization_state_defaults_token_endpoint_when_absent() {
        let json = r#"{"pkce_verifier":"v","csrf_token":"c","created_at":1}"#;
        let state: StoredAuthorizationState = serde_json::from_str(json).unwrap();

        assert_eq!(state.token_endpoint, None);
    }

    #[test]
    fn stored_authorization_state_round_trips_token_endpoint() {
        let pkce = PkceCodeVerifier::new("my-verifier".to_string());
        let csrf = CsrfToken::new("my-csrf".to_string());
        let state = StoredAuthorizationState::new(&pkce, &csrf)
            .with_token_endpoint(Some("https://auth.example.com/token".to_string()));

        let json = serde_json::to_string(&state).unwrap();
        let deserialized: StoredAuthorizationState = serde_json::from_str(&json).unwrap();

        assert_eq!(
            (
                deserialized.token_endpoint.as_deref(),
                format!("{deserialized:?}").contains("https://auth.example.com/token"),
            ),
            (Some("https://auth.example.com/token"), true)
        );
    }

    #[test]
    fn test_stored_authorization_state_records_expected_issuer() {
        let pkce = PkceCodeVerifier::new("my-verifier".to_string());
        let csrf = CsrfToken::new("my-csrf".to_string());
        let state = StoredAuthorizationState::new_with_expected_issuer(
            &pkce,
            &csrf,
            Some("https://auth.example.com".to_string()),
            false,
        );

        let json = serde_json::to_string(&state).unwrap();
        let deserialized: StoredAuthorizationState = serde_json::from_str(&json).unwrap();

        assert_eq!(
            deserialized.expected_issuer.as_deref(),
            Some("https://auth.example.com")
        );
        assert!(!deserialized.require_issuer);
    }

    #[test]
    fn test_stored_authorization_state_debug_redacts_secrets() {
        let pkce = PkceCodeVerifier::new("super-secret-verifier".to_string());
        let csrf = CsrfToken::new("super-secret-csrf".to_string());
        let state = StoredAuthorizationState::new(&pkce, &csrf).with_redirect_uri(
            "http://callback-user:callback-pass@127.0.0.1:41001/callback?ticket=callback-ticket#frag",
        );
        let debug_output = format!("{:?}", state);

        assert!(!debug_output.contains("super-secret-verifier"));
        assert!(!debug_output.contains("super-secret-csrf"));
        assert!(!debug_output.contains("callback-user"));
        assert!(!debug_output.contains("callback-pass"));
        assert!(!debug_output.contains("callback-ticket"));
        assert!(!debug_output.contains("#frag"));
        assert!(debug_output.contains("http://127.0.0.1:41001/callback"));
        assert!(debug_output.contains("[REDACTED]"));
        assert!(debug_output.contains("expected_issuer"));
        assert!(debug_output.contains("created_at"));
    }

    #[test]
    fn test_stored_credentials_debug_redacts_token_response() {
        use oauth2::{AccessToken, basic::BasicTokenType};

        use super::{OAuthTokenResponse, StoredCredentials};

        let token_response = OAuthTokenResponse::new(
            AccessToken::new("super-secret-access-token".to_string()),
            BasicTokenType::Bearer,
            VendorExtraTokenFields::default(),
        );
        let creds = StoredCredentials {
            client_id: "my-client".to_string(),
            token_response: Some(token_response),
            granted_scopes: vec![],
            token_received_at: None,
            issuer: None,
        };
        let debug_output = format!("{:?}", creds);

        assert!(!debug_output.contains("super-secret-access-token"));
        assert!(debug_output.contains("[REDACTED]"));
        assert!(debug_output.contains("my-client"));
    }

    #[test]
    fn test_stored_authorization_state_into_pkce_verifier() {
        let pkce = PkceCodeVerifier::new("original-verifier".to_string());
        let csrf = CsrfToken::new("csrf-token".to_string());
        let state = StoredAuthorizationState::new(&pkce, &csrf);

        let recovered = state.into_pkce_verifier();
        assert_eq!(recovered.secret(), "original-verifier");
    }

    #[test]
    fn test_stored_authorization_state_created_at() {
        let pkce = PkceCodeVerifier::new("verifier".to_string());
        let csrf = CsrfToken::new("csrf".to_string());
        let state = StoredAuthorizationState::new(&pkce, &csrf);

        assert!(state.created_at > 1577836800); // Jan 1, 2020
    }

    // -- state store --

    #[tokio::test]
    async fn test_in_memory_state_store_save_and_load() {
        let store = InMemoryStateStore::new();
        let pkce = PkceCodeVerifier::new("test-verifier".to_string());
        let csrf = CsrfToken::new("test-csrf".to_string());
        let state = StoredAuthorizationState::new(&pkce, &csrf);

        store.save("test-csrf", state).await.unwrap();

        let loaded = store.load("test-csrf").await.unwrap();
        assert!(loaded.is_some());
        let loaded = loaded.unwrap();
        assert_eq!(loaded.csrf_token, "test-csrf");
        assert_eq!(loaded.pkce_verifier, "test-verifier");
    }

    #[tokio::test]
    async fn test_in_memory_state_store_load_nonexistent() {
        let store = InMemoryStateStore::new();
        let result = store.load("nonexistent").await.unwrap();
        assert!(result.is_none());
    }

    #[tokio::test]
    async fn test_in_memory_state_store_delete() {
        let store = InMemoryStateStore::new();
        let pkce = PkceCodeVerifier::new("verifier".to_string());
        let csrf = CsrfToken::new("csrf".to_string());
        let state = StoredAuthorizationState::new(&pkce, &csrf);

        store.save("csrf", state).await.unwrap();
        store.delete("csrf").await.unwrap();

        let result = store.load("csrf").await.unwrap();
        assert!(result.is_none());
    }

    #[tokio::test]
    async fn test_in_memory_state_store_overwrite() {
        let store = InMemoryStateStore::new();
        let csrf_key = "same-csrf";

        let pkce1 = PkceCodeVerifier::new("verifier-1".to_string());
        let csrf1 = CsrfToken::new(csrf_key.to_string());
        let state1 = StoredAuthorizationState::new(&pkce1, &csrf1);
        store.save(csrf_key, state1).await.unwrap();

        let pkce2 = PkceCodeVerifier::new("verifier-2".to_string());
        let csrf2 = CsrfToken::new(csrf_key.to_string());
        let state2 = StoredAuthorizationState::new(&pkce2, &csrf2);
        store.save(csrf_key, state2).await.unwrap();

        let loaded = store.load(csrf_key).await.unwrap().unwrap();
        assert_eq!(loaded.pkce_verifier, "verifier-2");
    }

    #[tokio::test]
    async fn test_in_memory_state_store_concurrent_access() {
        let store = Arc::new(InMemoryStateStore::new());
        let mut handles = vec![];

        for i in 0..10 {
            let store = Arc::clone(&store);
            let handle = tokio::spawn(async move {
                let csrf_key = format!("csrf-{}", i);
                let verifier = format!("verifier-{}", i);

                let pkce = PkceCodeVerifier::new(verifier.clone());
                let csrf = CsrfToken::new(csrf_key.clone());
                let state = StoredAuthorizationState::new(&pkce, &csrf);

                store.save(&csrf_key, state).await.unwrap();
                let loaded = store.load(&csrf_key).await.unwrap().unwrap();
                assert_eq!(loaded.pkce_verifier, verifier);

                store.delete(&csrf_key).await.unwrap();
                let deleted = store.load(&csrf_key).await.unwrap();
                assert!(deleted.is_none());
            });
            handles.push(handle);
        }

        for handle in handles {
            handle.await.unwrap();
        }
    }

    #[tokio::test]
    async fn test_custom_state_store_with_authorization_manager() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        #[derive(Debug, Default)]
        struct TrackingStateStore {
            inner: InMemoryStateStore,
            save_count: AtomicUsize,
            load_count: AtomicUsize,
            delete_count: AtomicUsize,
        }

        #[async_trait::async_trait]
        impl StateStore for TrackingStateStore {
            async fn save(
                &self,
                csrf_token: &str,
                state: StoredAuthorizationState,
            ) -> Result<(), AuthError> {
                self.save_count.fetch_add(1, Ordering::SeqCst);
                self.inner.save(csrf_token, state).await
            }

            async fn load(
                &self,
                csrf_token: &str,
            ) -> Result<Option<StoredAuthorizationState>, AuthError> {
                self.load_count.fetch_add(1, Ordering::SeqCst);
                self.inner.load(csrf_token).await
            }

            async fn delete(&self, csrf_token: &str) -> Result<(), AuthError> {
                self.delete_count.fetch_add(1, Ordering::SeqCst);
                self.inner.delete(csrf_token).await
            }
        }

        let store = TrackingStateStore::default();
        let pkce = PkceCodeVerifier::new("test-verifier".to_string());
        let csrf = CsrfToken::new("test-csrf".to_string());
        let state = StoredAuthorizationState::new(&pkce, &csrf);

        store.save("test-csrf", state).await.unwrap();
        assert_eq!(store.save_count.load(Ordering::SeqCst), 1);

        let _ = store.load("test-csrf").await.unwrap();
        assert_eq!(store.load_count.load(Ordering::SeqCst), 1);

        store.delete("test-csrf").await.unwrap();
        assert_eq!(store.delete_count.load(Ordering::SeqCst), 1);

        let mut manager = AuthorizationManager::new("http://localhost").await.unwrap();
        manager.set_state_store(TrackingStateStore::default());
    }

    async fn manager_with_registration_response(body: serde_json::Value) -> AuthorizationManager {
        let client = RecordingOAuthHttpClient::with_responses(vec![http_response(201, body)]);
        let mut manager = AuthorizationManager::new_with_oauth_http_client(
            "https://mcp.example.com/mcp",
            Arc::new(client),
        )
        .await
        .unwrap();
        manager.set_metadata(AuthorizationMetadata {
            authorization_endpoint: "https://auth.example.com/authorize".to_string(),
            token_endpoint: "https://auth.example.com/token".to_string(),
            registration_endpoint: Some("https://auth.example.com/register".to_string()),
            ..Default::default()
        });
        manager
    }

    #[tokio::test]
    async fn request_client_registration_returns_what_the_server_registered() {
        let manager = manager_with_registration_response(serde_json::json!({
            "client_id": "client-1",
            "client_secret": "secret-1",
            "client_name": "Renamed By Server",
            "redirect_uris": ["http://localhost/callback", "http://localhost/other"],
            "token_endpoint_auth_method": "client_secret_basic"
        }))
        .await;

        let registration = manager
            .request_client_registration("My MCP Client", "http://localhost/callback", &[])
            .await
            .unwrap();

        assert_eq!(
            (
                registration.client_id.as_str(),
                registration.client_secret.as_deref(),
                registration.client_name.as_deref(),
                registration.redirect_uris,
                registration
                    .additional_fields
                    .get("token_endpoint_auth_method"),
            ),
            (
                "client-1",
                Some("secret-1"),
                Some("Renamed By Server"),
                vec![
                    "http://localhost/callback".to_string(),
                    "http://localhost/other".to_string(),
                ],
                Some(&serde_json::json!("client_secret_basic")),
            )
        );
    }

    #[tokio::test]
    async fn request_client_registration_returns_an_empty_client_secret_as_sent() {
        let manager = manager_with_registration_response(serde_json::json!({
            "client_id": "client-1",
            "client_secret": "",
            "redirect_uris": ["http://localhost/callback"]
        }))
        .await;

        let registration = manager
            .request_client_registration("My MCP Client", "http://localhost/callback", &[])
            .await
            .unwrap();

        assert_eq!(registration.client_secret.as_deref(), Some(""));
    }

    #[tokio::test]
    async fn request_client_registration_leaves_the_manager_unconfigured() {
        let manager = manager_with_registration_response(serde_json::json!({
            "client_id": "client-1",
            "redirect_uris": ["http://localhost/callback"]
        }))
        .await;
        manager
            .request_client_registration("My MCP Client", "http://localhost/callback", &[])
            .await
            .unwrap();

        let error = manager.get_authorization_url(&[]).await.unwrap_err();

        assert_eq!(
            error.to_string(),
            "Internal error: OAuth client not configured"
        );
    }

    #[tokio::test]
    async fn request_client_registration_fails_without_metadata() {
        let manager = AuthorizationManager::new_with_oauth_http_client(
            "https://mcp.example.com/mcp",
            Arc::new(RecordingOAuthHttpClient::default()),
        )
        .await
        .unwrap();

        let error = manager
            .request_client_registration("My MCP Client", "http://localhost/callback", &[])
            .await
            .unwrap_err();

        assert!(
            matches!(error, AuthError::NoAuthorizationSupport),
            "expected NoAuthorizationSupport, found {error}"
        );
    }

    /// Helper: create an AuthorizationManager with minimal metadata so
    /// `configure_client` can be exercised without a live server.
    async fn manager_with_metadata(
        metadata_override: Option<AuthorizationMetadata>,
    ) -> AuthorizationManager {
        let mut mgr = AuthorizationManager::new("http://localhost").await.unwrap();
        mgr.set_metadata(metadata_override.unwrap_or(AuthorizationMetadata {
            authorization_endpoint: "http://localhost/authorize".to_string(),
            token_endpoint: "http://localhost/token".to_string(),
            ..Default::default()
        }));
        mgr
    }

    #[tokio::test]
    async fn initialize_from_store_clears_dcr_credentials_when_issuer_changes() {
        let store = InMemoryCredentialStore::new();
        store
            .save(StoredCredentials {
                client_id: "dcr-client".to_string(),
                token_response: Some(make_token_response("old-token", Some(3600))),
                granted_scopes: vec![],
                token_received_at: Some(AuthorizationManager::now_epoch_secs()),
                issuer: Some("https://old.example.com".to_string()),
            })
            .await
            .unwrap();
        let mut manager = manager_with_metadata(Some(AuthorizationMetadata {
            authorization_endpoint: "https://new.example.com/authorize".to_string(),
            token_endpoint: "https://new.example.com/token".to_string(),
            issuer: Some("https://new.example.com".to_string()),
            ..Default::default()
        }))
        .await;
        manager.set_credential_store(store.clone());

        let initialized = manager.initialize_from_store().await.unwrap();
        let credentials_cleared = store.load().await.unwrap().is_none();

        assert_eq!((initialized, credentials_cleared), (false, true));
    }

    /// A store holding a token that `client_id` saved with `issuer` recorded.
    async fn store_with_token_recorded_for(
        client_id: &str,
        issuer: Option<&str>,
    ) -> InMemoryCredentialStore {
        let store = InMemoryCredentialStore::new();
        store
            .save(
                StoredCredentials::new(
                    client_id.to_string(),
                    Some(make_token_response("saved-token", Some(3600))),
                    vec![],
                    Some(AuthorizationManager::now_epoch_secs()),
                )
                .with_issuer(issuer.map(str::to_string)),
            )
            .await
            .unwrap();
        store
    }

    /// Metadata for the authorization server at `https://auth.example.com`.
    fn auth_server_metadata(issuer: Option<&str>) -> AuthorizationMetadata {
        AuthorizationMetadata {
            authorization_endpoint: "https://auth.example.com/authorize".to_string(),
            token_endpoint: "https://auth.example.com/token".to_string(),
            issuer: issuer.map(str::to_string),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn initialize_from_store_discards_credentials_when_metadata_has_no_issuer() {
        let store =
            store_with_token_recorded_for("dcr-client", Some("https://old.example.com")).await;
        let mut manager = manager_with_metadata(Some(auth_server_metadata(None))).await;
        manager.set_credential_store(store.clone());

        let initialized = manager.initialize_from_store().await.unwrap();
        let credentials_cleared = store.load().await.unwrap().is_none();

        assert_eq!((initialized, credentials_cleared), (false, true));
    }

    #[rstest]
    #[case::metadata_with_an_issuer(Some("https://auth.example.com"))]
    #[case::metadata_without_an_issuer(None)]
    #[tokio::test]
    async fn initialize_from_store_discards_credentials_saved_without_an_issuer(
        #[case] metadata_issuer: Option<&str>,
    ) {
        let store = store_with_token_recorded_for("dcr-client", None).await;
        let mut manager = manager_with_metadata(Some(auth_server_metadata(metadata_issuer))).await;
        manager.set_credential_store(store.clone());

        let initialized = manager.initialize_from_store().await.unwrap();
        let credentials_cleared = store.load().await.unwrap().is_none();

        assert_eq!((initialized, credentials_cleared), (false, true));
    }

    #[rstest]
    #[case::recorded_for_another_issuer(Some("https://old.example.com"))]
    #[case::saved_without_an_issuer(None)]
    #[tokio::test]
    async fn initialize_from_store_keeps_a_metadata_url_client_id_when_metadata_has_no_issuer(
        #[case] stored_issuer: Option<&str>,
    ) {
        let client_id = "https://client.example.com/client-metadata.json";
        let store = store_with_token_recorded_for(client_id, stored_issuer).await;
        let mut manager = manager_with_metadata(Some(auth_server_metadata(None))).await;
        manager.set_credential_store(store.clone());

        let initialized = manager.initialize_from_store().await.unwrap();
        let stored = store.load().await.unwrap().unwrap();

        assert_eq!(
            (
                initialized,
                stored.client_id.as_str(),
                stored.token_response.is_some(),
                stored.issuer.as_deref(),
            ),
            (
                false,
                client_id,
                false,
                Some("https://auth.example.com/token"),
            )
        );
    }

    #[tokio::test]
    async fn initialize_from_store_restores_credentials_recorded_for_the_token_endpoint_when_metadata_has_no_issuer()
     {
        let store =
            store_with_token_recorded_for("dcr-client", Some("https://auth.example.com/token"))
                .await;
        let mut manager = manager_with_metadata(Some(auth_server_metadata(None))).await;
        manager.set_credential_store(store.clone());

        let initialized = manager.initialize_from_store().await.unwrap();
        let credentials_kept = store.load().await.unwrap().is_some();

        assert_eq!((initialized, credentials_kept), (true, true));
    }

    #[rstest]
    #[case::another_issuer("https://evil.example.com")]
    #[case::the_same_server_now_publishing_an_issuer("https://auth.example.com")]
    #[tokio::test]
    async fn initialize_from_store_discards_credentials_when_only_the_token_endpoint_matches(
        #[case] metadata_issuer: &str,
    ) {
        let store =
            store_with_token_recorded_for("dcr-client", Some("https://auth.example.com/token"))
                .await;
        let mut manager =
            manager_with_metadata(Some(auth_server_metadata(Some(metadata_issuer)))).await;
        manager.set_credential_store(store.clone());

        let initialized = manager.initialize_from_store().await.unwrap();
        let credentials_cleared = store.load().await.unwrap().is_none();

        assert_eq!((initialized, credentials_cleared), (false, true));
    }

    async fn store_with_saved_token() -> InMemoryCredentialStore {
        let store = InMemoryCredentialStore::new();
        store
            .save(StoredCredentials {
                client_id: "saved-client".to_string(),
                token_response: Some(make_token_response("saved-token", Some(3600))),
                granted_scopes: vec![],
                token_received_at: Some(AuthorizationManager::now_epoch_secs()),
                issuer: Some("https://auth.example.com".to_string()),
            })
            .await
            .unwrap();
        store
    }

    /// The protected resource metadata of `https://mcp.example.com/mcp` and the
    /// authorization server metadata it leads to.
    fn published_metadata_responses() -> Vec<HttpResponse> {
        vec![
            http_response(
                200,
                serde_json::json!({
                    "resource": "https://mcp.example.com/mcp",
                    "authorization_servers": ["https://auth.example.com"]
                }),
            ),
            http_response(
                200,
                serde_json::json!({
                    "issuer": "https://auth.example.com",
                    "authorization_endpoint": "https://auth.example.com/authorize",
                    "token_endpoint": "https://auth.example.com/token"
                }),
            ),
        ]
    }

    fn requested_uris(recorder: &RecordingOAuthHttpClient) -> Vec<String> {
        recorder
            .requests()
            .into_iter()
            .map(|request| request.uri)
            .collect()
    }

    #[tokio::test]
    async fn initialize_from_store_does_not_probe_the_resource_when_well_known_metadata_is_published()
     {
        let client = RecordingOAuthHttpClient::with_responses(published_metadata_responses());
        let recorder = client.clone();
        let mut manager = AuthorizationManager::new_with_oauth_http_client(
            "https://mcp.example.com/mcp",
            Arc::new(client),
        )
        .await
        .unwrap();
        manager.set_credential_store(store_with_saved_token().await);

        manager.initialize_from_store().await.unwrap();

        assert_eq!(
            requested_uris(&recorder),
            [
                "https://mcp.example.com/.well-known/oauth-protected-resource/mcp",
                "https://auth.example.com/.well-known/oauth-authorization-server",
            ]
        );
    }

    #[tokio::test]
    async fn initialize_from_store_probes_the_resource_when_no_well_known_metadata_is_published() {
        let mut responses = vec![
            // none of the three well-known candidates serves the document
            empty_response(404),
            empty_response(404),
            empty_response(404),
            challenge_response(r#"Bearer resource_metadata="https://mcp.example.com/prm""#),
        ];
        responses.extend(published_metadata_responses());
        let client = RecordingOAuthHttpClient::with_responses(responses);
        let recorder = client.clone();
        let mut manager = AuthorizationManager::new_with_oauth_http_client(
            "https://mcp.example.com/mcp",
            Arc::new(client),
        )
        .await
        .unwrap();
        manager.set_credential_store(store_with_saved_token().await);

        manager.initialize_from_store().await.unwrap();

        assert_eq!(
            requested_uris(&recorder),
            [
                "https://mcp.example.com/.well-known/oauth-protected-resource/mcp",
                "https://mcp.example.com/mcp/.well-known/oauth-protected-resource",
                "https://mcp.example.com/.well-known/oauth-protected-resource",
                "https://mcp.example.com/mcp",
                "https://mcp.example.com/prm",
                "https://auth.example.com/.well-known/oauth-authorization-server",
            ]
        );
    }

    #[tokio::test]
    async fn initialize_from_store_prefers_advertised_metadata_over_a_parent_path_document() {
        let mut responses = vec![
            empty_response(404),
            empty_response(404),
            http_response(
                200,
                serde_json::json!({
                    "resource": "https://mcp.example.com/",
                    "authorization_servers": ["https://other-auth.example.com"]
                }),
            ),
            challenge_response(r#"Bearer resource_metadata="https://mcp.example.com/prm""#),
        ];
        responses.extend(published_metadata_responses());
        let client = RecordingOAuthHttpClient::with_responses(responses);
        let recorder = client.clone();
        let mut manager = AuthorizationManager::new_with_oauth_http_client(
            "https://mcp.example.com/mcp",
            Arc::new(client),
        )
        .await
        .unwrap();
        manager.set_credential_store(store_with_saved_token().await);

        let initialized = manager.initialize_from_store().await.unwrap();

        assert!(initialized);
        assert_eq!(
            requested_uris(&recorder),
            [
                "https://mcp.example.com/.well-known/oauth-protected-resource/mcp",
                "https://mcp.example.com/mcp/.well-known/oauth-protected-resource",
                "https://mcp.example.com/.well-known/oauth-protected-resource",
                "https://mcp.example.com/mcp",
                "https://mcp.example.com/prm",
                "https://auth.example.com/.well-known/oauth-authorization-server",
            ]
        );
    }

    #[tokio::test]
    async fn initialize_from_store_probes_the_resource_when_a_well_known_request_fails() {
        let mut responses = vec![
            empty_response(500),
            challenge_response(r#"Bearer resource_metadata="https://mcp.example.com/prm""#),
        ];
        responses.extend(published_metadata_responses());
        let client = RecordingOAuthHttpClient::with_responses(responses);
        let recorder = client.clone();
        let mut manager = AuthorizationManager::new_with_oauth_http_client(
            "https://mcp.example.com/mcp",
            Arc::new(client),
        )
        .await
        .unwrap();
        manager.set_credential_store(store_with_saved_token().await);

        let initialized = manager.initialize_from_store().await.unwrap();

        assert!(initialized);
        assert_eq!(
            requested_uris(&recorder),
            [
                "https://mcp.example.com/.well-known/oauth-protected-resource/mcp",
                "https://mcp.example.com/mcp",
                "https://mcp.example.com/prm",
                "https://auth.example.com/.well-known/oauth-authorization-server",
            ]
        );
    }

    #[tokio::test]
    async fn initialize_from_store_reports_the_well_known_failure_when_nothing_is_advertised() {
        let client = RecordingOAuthHttpClient::with_responses(vec![
            empty_response(500),
            empty_response(406),
        ]);
        let mut manager = AuthorizationManager::new_with_oauth_http_client(
            "https://mcp.example.com/mcp",
            Arc::new(client),
        )
        .await
        .unwrap();
        manager.set_credential_store(store_with_saved_token().await);

        let error = manager.initialize_from_store().await.unwrap_err();

        assert!(matches!(
            error,
            AuthError::DiscoveryRequestFailed { url, .. }
                if url.as_str() == "https://mcp.example.com/.well-known/oauth-protected-resource/mcp"
        ));
    }

    #[tokio::test]
    async fn initialize_from_store_uses_a_parent_path_document_when_nothing_is_advertised() {
        let authorization_server_metadata = published_metadata_responses().pop().unwrap();
        let client = RecordingOAuthHttpClient::with_responses(vec![
            empty_response(404),
            empty_response(404),
            http_response(
                200,
                serde_json::json!({
                    "resource": "https://mcp.example.com/",
                    "authorization_servers": ["https://auth.example.com"]
                }),
            ),
            empty_response(406),
            authorization_server_metadata,
        ]);
        let recorder = client.clone();
        let mut manager = AuthorizationManager::new_with_oauth_http_client(
            "https://mcp.example.com/mcp",
            Arc::new(client),
        )
        .await
        .unwrap();
        manager.set_credential_store(store_with_saved_token().await);

        let initialized = manager.initialize_from_store().await.unwrap();

        assert!(initialized);
        assert_eq!(
            requested_uris(&recorder),
            [
                "https://mcp.example.com/.well-known/oauth-protected-resource/mcp",
                "https://mcp.example.com/mcp/.well-known/oauth-protected-resource",
                "https://mcp.example.com/.well-known/oauth-protected-resource",
                "https://mcp.example.com/mcp",
                "https://auth.example.com/.well-known/oauth-authorization-server",
            ]
        );
    }

    #[tokio::test]
    async fn set_credentials_does_not_probe_the_resource_when_well_known_metadata_is_published() {
        let client = RecordingOAuthHttpClient::with_responses(published_metadata_responses());
        let recorder = client.clone();
        let mut state = super::OAuthState::new_with_oauth_http_client(
            "https://mcp.example.com/mcp",
            Arc::new(client),
        )
        .await
        .unwrap();

        state
            .set_credentials(
                "saved-client",
                make_token_response("saved-token", Some(3600)),
            )
            .await
            .unwrap();

        assert_eq!(
            requested_uris(&recorder),
            [
                "https://mcp.example.com/.well-known/oauth-protected-resource/mcp",
                "https://auth.example.com/.well-known/oauth-authorization-server",
            ]
        );
    }

    fn test_client_config() -> OAuthClientConfig {
        OAuthClientConfig {
            client_id: "my-client".to_string(),
            client_secret: Some("my-secret".to_string()),
            scopes: vec![],
            redirect_uri: "http://localhost/callback".to_string(),
            application_type: None,
        }
    }

    #[tokio::test]
    async fn test_configure_client_uses_client_secret_post_from_metadata() {
        let mut additional_fields = HashMap::new();
        additional_fields.insert(
            "token_endpoint_auth_methods_supported".to_string(),
            serde_json::json!(["client_secret_post"]),
        );
        let meta = AuthorizationMetadata {
            authorization_endpoint: "http://localhost/authorize".to_string(),
            token_endpoint: "http://localhost/token".to_string(),
            additional_fields,
            ..Default::default()
        };
        let mut mgr = manager_with_metadata(Some(meta)).await;
        mgr.configure_client(test_client_config()).unwrap();
        assert!(matches!(
            mgr.oauth_client.as_ref().unwrap().auth_type(),
            AuthType::RequestBody
        ));
    }

    #[tokio::test]
    async fn test_configure_client_defaults_to_basic_auth() {
        let mut mgr = manager_with_metadata(None).await;
        mgr.configure_client(test_client_config()).unwrap();
        assert!(matches!(
            mgr.oauth_client.as_ref().unwrap().auth_type(),
            AuthType::BasicAuth
        ));
    }

    #[tokio::test]
    async fn test_configure_client_with_explicit_basic_in_metadata() {
        let mut additional_fields = HashMap::new();
        additional_fields.insert(
            "token_endpoint_auth_methods_supported".to_string(),
            serde_json::json!(["client_secret_basic"]),
        );
        let meta = AuthorizationMetadata {
            authorization_endpoint: "http://localhost/authorize".to_string(),
            token_endpoint: "http://localhost/token".to_string(),
            additional_fields,
            ..Default::default()
        };
        let mut mgr = manager_with_metadata(Some(meta)).await;
        mgr.configure_client(test_client_config()).unwrap();
        assert!(matches!(
            mgr.oauth_client.as_ref().unwrap().auth_type(),
            AuthType::BasicAuth
        ));
    }

    #[tokio::test]
    async fn test_configure_client_ignores_unsupported_auth_methods_in_metadata() {
        let mut additional_fields = HashMap::new();
        additional_fields.insert(
            "token_endpoint_auth_methods_supported".to_string(),
            serde_json::json!(["private_key_jwt"]),
        );
        let meta = AuthorizationMetadata {
            authorization_endpoint: "http://localhost/authorize".to_string(),
            token_endpoint: "http://localhost/token".to_string(),
            additional_fields,
            ..Default::default()
        };
        let mut mgr = manager_with_metadata(Some(meta)).await;
        // Unsupported method should fall through to default (basic auth)
        mgr.configure_client(test_client_config()).unwrap();
        assert!(matches!(
            mgr.oauth_client.as_ref().unwrap().auth_type(),
            AuthType::BasicAuth
        ));
    }

    #[tokio::test]
    async fn test_configure_client_prefers_basic_when_both_methods_supported() {
        let mut additional_fields = HashMap::new();
        additional_fields.insert(
            "token_endpoint_auth_methods_supported".to_string(),
            serde_json::json!(["client_secret_post", "client_secret_basic"]),
        );
        let meta = AuthorizationMetadata {
            authorization_endpoint: "http://localhost/authorize".to_string(),
            token_endpoint: "http://localhost/token".to_string(),
            additional_fields,
            ..Default::default()
        };
        let mut mgr = manager_with_metadata(Some(meta)).await;
        mgr.configure_client(test_client_config()).unwrap();
        assert!(matches!(
            mgr.oauth_client.as_ref().unwrap().auth_type(),
            AuthType::BasicAuth
        ));
    }
    // -- metadata deserialization --

    #[test]
    fn test_code_challenge_methods_supported_deserialization() {
        let json = r#"{
            "authorization_endpoint": "https://auth.example.com/authorize",
            "token_endpoint": "https://auth.example.com/token",
            "code_challenge_methods_supported": ["S256", "plain"]
        }"#;
        let metadata: AuthorizationMetadata = serde_json::from_str(json).unwrap();
        let methods = metadata.code_challenge_methods_supported.unwrap();
        assert!(methods.contains(&"S256".to_string()));
        assert!(methods.contains(&"plain".to_string()));
    }

    #[test]
    fn test_code_challenge_methods_supported_missing_from_json() {
        let json = r#"{
            "authorization_endpoint": "https://auth.example.com/authorize",
            "token_endpoint": "https://auth.example.com/token"
        }"#;
        let metadata: AuthorizationMetadata = serde_json::from_str(json).unwrap();
        assert!(metadata.code_challenge_methods_supported.is_none());
    }

    // -- server validation --

    #[tokio::test]
    async fn test_validate_as_metadata_rejects_unsupported_response_type() {
        let mut manager = AuthorizationManager::new("https://example.com")
            .await
            .unwrap();
        let metadata = AuthorizationMetadata {
            authorization_endpoint: "https://auth.example.com/authorize".to_string(),
            token_endpoint: "https://auth.example.com/token".to_string(),
            response_types_supported: Some(vec!["token".to_string()]),
            ..Default::default()
        };
        manager.set_metadata(metadata);
        assert!(manager.validate_server_metadata("code").is_err());
    }

    fn as_metadata_with_pkce(methods: Option<Vec<String>>) -> AuthorizationMetadata {
        AuthorizationMetadata {
            authorization_endpoint: "https://auth.example.com/authorize".to_string(),
            token_endpoint: "https://auth.example.com/token".to_string(),
            response_types_supported: Some(vec!["code".to_string()]),
            code_challenge_methods_supported: methods,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn test_validate_as_metadata_rejects_without_pkce_s256() {
        let mut manager = AuthorizationManager::new("https://example.com")
            .await
            .unwrap();
        manager.set_metadata(as_metadata_with_pkce(Some(vec!["plain".to_string()])));
        assert!(matches!(
            manager.validate_server_metadata("code"),
            Err(AuthError::PkceUnsupported)
        ));
    }

    #[tokio::test]
    async fn test_validate_as_metadata_allows_absent_pkce_methods_by_default() {
        let mut manager = AuthorizationManager::new("https://example.com")
            .await
            .unwrap();
        manager.set_metadata(as_metadata_with_pkce(None));
        assert!(manager.validate_server_metadata("code").is_ok());
    }

    #[tokio::test]
    async fn test_validate_as_metadata_passes_with_pkce_s256() {
        let mut manager = AuthorizationManager::new("https://example.com")
            .await
            .unwrap();
        manager.set_metadata(as_metadata_with_pkce(Some(vec!["S256".to_string()])));
        assert!(manager.validate_server_metadata("code").is_ok());
    }

    #[tokio::test]
    async fn test_validate_as_metadata_passes_without_metadata() {
        let manager = AuthorizationManager::new("https://example.com")
            .await
            .unwrap();
        assert!(manager.validate_server_metadata("code").is_ok());
    }

    // -- authorization flow --

    #[tokio::test]
    async fn test_authorization_url_is_valid() {
        let base_url = "https://mcp.example.com/api";
        let auth_endpoint = "https://auth.example.com/authorize";
        let mut manager = AuthorizationManager::new(base_url).await.unwrap();

        let metadata = AuthorizationMetadata {
            authorization_endpoint: auth_endpoint.to_string(),
            token_endpoint: "https://auth.example.com/token".to_string(),
            registration_endpoint: None,
            issuer: None,
            jwks_uri: None,
            scopes_supported: None,
            response_types_supported: Some(vec!["code".to_string()]),
            code_challenge_methods_supported: Some(vec!["S256".to_string()]),
            additional_fields: std::collections::HashMap::new(),
        };
        manager.set_metadata(metadata);
        manager.configure_client_id("test-client-id").unwrap();

        let auth_url = manager
            .get_authorization_url(&["read", "write"])
            .await
            .unwrap();
        let parsed = Url::parse(&auth_url).unwrap();

        assert!(auth_url.starts_with(auth_endpoint));

        let params: std::collections::HashMap<_, _> = parsed.query_pairs().collect();

        assert_eq!(
            params.get("response_type").map(|v| v.as_ref()),
            Some("code")
        );
        assert_eq!(
            params.get("client_id").map(|v| v.as_ref()),
            Some("test-client-id")
        );
        assert!(params.contains_key("state"));
        assert_eq!(
            params.get("redirect_uri").map(|v| v.as_ref()),
            Some(base_url)
        );
        assert!(params.contains_key("code_challenge"));
        assert_eq!(
            params.get("code_challenge_method").map(|v| v.as_ref()),
            Some("S256")
        );
        assert_eq!(params.get("resource").map(|v| v.as_ref()), Some(base_url));

        let scope = params
            .get("scope")
            .map(|v| v.to_string())
            .unwrap_or_default();
        assert!(scope.contains("read"));
        assert!(scope.contains("write"));
    }

    #[tokio::test]
    async fn authorization_url_uses_discovered_resource() {
        let base_url = "https://mcp.example.com/mcp";
        let auth_endpoint = "https://auth.example.com/authorize";
        let mut manager = AuthorizationManager::new(base_url).await.unwrap();

        let metadata = AuthorizationMetadata {
            authorization_endpoint: auth_endpoint.to_string(),
            token_endpoint: "https://auth.example.com/token".to_string(),
            registration_endpoint: None,
            issuer: None,
            jwks_uri: None,
            scopes_supported: None,
            response_types_supported: Some(vec!["code".to_string()]),
            code_challenge_methods_supported: Some(vec!["S256".to_string()]),
            additional_fields: std::collections::HashMap::new(),
        };
        manager.set_metadata(metadata);
        manager.configure_client_id("test-client-id").unwrap();
        *manager.discovered_resource.write().await = Some("https://mcp.example.com".to_string());

        let auth_url = manager.get_authorization_url(&["read"]).await.unwrap();
        let parsed = Url::parse(&auth_url).unwrap();
        let params: std::collections::HashMap<_, _> = parsed.query_pairs().collect();

        assert_eq!(
            params.get("resource").map(|v| v.as_ref()),
            Some("https://mcp.example.com")
        );
    }

    #[tokio::test]
    async fn authorization_url_uses_default_resource_without_protected_resource_document() {
        let base_url = "https://mcp.example.com/mcp";
        let auth_endpoint = "https://auth.example.com/authorize";
        let mut manager = AuthorizationManager::new(base_url).await.unwrap();

        let metadata = AuthorizationMetadata {
            authorization_endpoint: auth_endpoint.to_string(),
            token_endpoint: "https://auth.example.com/token".to_string(),
            registration_endpoint: None,
            issuer: None,
            jwks_uri: None,
            scopes_supported: None,
            response_types_supported: Some(vec!["code".to_string()]),
            code_challenge_methods_supported: Some(vec!["S256".to_string()]),
            additional_fields: std::collections::HashMap::new(),
        };
        manager.set_metadata(metadata);
        manager.configure_client_id("test-client-id").unwrap();

        let auth_url = manager.get_authorization_url(&["read"]).await.unwrap();
        let parsed = Url::parse(&auth_url).unwrap();
        let params: std::collections::HashMap<_, _> = parsed.query_pairs().collect();

        assert_eq!(params.get("resource").map(|v| v.as_ref()), Some(base_url));
    }

    #[test]
    fn authorization_callback_parses_optional_issuer() {
        let callback = AuthorizationCallback::from_redirect_url(
            "http://localhost/callback?code=abc&state=csrf&iss=https%3A%2F%2Fauth.example.com",
        )
        .unwrap();

        assert_eq!(callback.code, "abc");
        assert_eq!(callback.csrf_token, "csrf");
        assert_eq!(callback.issuer.as_deref(), Some("https://auth.example.com"));
    }

    #[test]
    fn authorization_callback_requires_code_and_state() {
        let missing_code = AuthorizationCallback::from_redirect_url(
            "http://localhost/callback?state=csrf&iss=https%3A%2F%2Fauth.example.com",
        );
        assert!(matches!(
            missing_code,
            Err(AuthError::AuthorizationFailed(message)) if message.contains("missing code")
        ));

        let missing_state = AuthorizationCallback::from_redirect_url(
            "http://localhost/callback?code=abc&iss=https%3A%2F%2Fauth.example.com",
        );
        assert!(matches!(
            missing_state,
            Err(AuthError::AuthorizationFailed(message)) if message.contains("missing state")
        ));
    }

    #[rstest]
    #[case::matching_issuer(
        Some("https://auth.example.com"),
        false,
        Some("https://auth.example.com")
    )]
    #[case::missing_issuer_when_not_required(Some("https://auth.example.com"), false, None)]
    fn validate_authorization_response_issuer_accepts_valid_cases(
        #[case] expected_issuer: Option<&str>,
        #[case] require_issuer: bool,
        #[case] received_issuer: Option<&str>,
    ) {
        let pkce = PkceCodeVerifier::new("verifier".to_string());
        let csrf = CsrfToken::new("csrf".to_string());
        let state = StoredAuthorizationState::new_with_expected_issuer(
            &pkce,
            &csrf,
            expected_issuer.map(str::to_owned),
            require_issuer,
        );

        assert!(
            AuthorizationManager::validate_authorization_response_issuer(&state, received_issuer)
                .is_ok()
        );
    }

    #[derive(Clone, Copy, Debug)]
    enum ExpectedIssuerError {
        Missing {
            expected_issuer: &'static str,
        },
        NotRecorded,
        Mismatch {
            expected_issuer: &'static str,
            received_issuer: &'static str,
        },
    }

    fn assert_expected_issuer_error(error: AuthError, expected: ExpectedIssuerError) {
        match expected {
            ExpectedIssuerError::Missing { expected_issuer } => assert!(matches!(
                error,
                AuthError::AuthorizationServerMissingIssuer { expected_issuer: actual }
                    if actual == expected_issuer
            )),
            ExpectedIssuerError::NotRecorded => assert!(
                matches!(error, AuthError::AuthorizationFailed(message) if message.contains("expected issuer was not recorded"))
            ),
            ExpectedIssuerError::Mismatch {
                expected_issuer,
                received_issuer,
            } => assert!(matches!(
                error,
                AuthError::AuthorizationServerMismatch {
                    expected_issuer: actual_expected,
                    received_issuer: actual_received
                } if actual_expected == expected_issuer && actual_received == received_issuer
            )),
        }
    }

    #[rstest]
    #[case::requires_advertised_issuer(
        Some("https://auth.example.com"),
        true,
        None,
        ExpectedIssuerError::Missing {
            expected_issuer: "https://auth.example.com",
        }
    )]
    #[case::present_issuer_without_expected(
        None,
        false,
        Some("https://auth.example.com"),
        ExpectedIssuerError::NotRecorded
    )]
    #[case::required_issuer_without_expected(None, true, None, ExpectedIssuerError::NotRecorded)]
    #[case::mismatched_issuer(
        Some("https://auth.example.com"),
        false,
        Some("https://evil.example.com"),
        ExpectedIssuerError::Mismatch {
            expected_issuer: "https://auth.example.com",
            received_issuer: "https://evil.example.com",
        }
    )]
    fn validate_authorization_response_issuer_rejects_invalid_cases(
        #[case] expected_issuer: Option<&str>,
        #[case] require_issuer: bool,
        #[case] received_issuer: Option<&str>,
        #[case] expected_error: ExpectedIssuerError,
    ) {
        let pkce = PkceCodeVerifier::new("verifier".to_string());
        let csrf = CsrfToken::new("csrf".to_string());
        let state = StoredAuthorizationState::new_with_expected_issuer(
            &pkce,
            &csrf,
            expected_issuer.map(str::to_owned),
            require_issuer,
        );

        let error =
            AuthorizationManager::validate_authorization_response_issuer(&state, received_issuer)
                .unwrap_err();

        assert_expected_issuer_error(error, expected_error);
    }

    #[tokio::test]
    async fn authorization_url_stores_expected_issuer_for_callback_validation() {
        let mut manager = manager_with_metadata(Some(AuthorizationMetadata {
            authorization_endpoint: "https://auth.example.com/authorize".to_string(),
            token_endpoint: "https://auth.example.com/token".to_string(),
            issuer: Some("https://auth.example.com".to_string()),
            ..Default::default()
        }))
        .await;
        manager.configure_client_id("test-client-id").unwrap();

        let auth_url = manager.get_authorization_url(&[]).await.unwrap();
        let parsed = Url::parse(&auth_url).unwrap();
        let state = parsed
            .query_pairs()
            .find_map(|(key, value)| (key == "state").then(|| value.into_owned()))
            .expect("authorization URL should contain state");

        let stored_state = manager
            .state_store
            .load(&state)
            .await
            .unwrap()
            .expect("authorization state should be stored");
        assert_eq!(
            stored_state.expected_issuer.as_deref(),
            Some("https://auth.example.com")
        );
    }

    #[rstest]
    #[case::missing_required_issuer(None)]
    #[case::mismatched_issuer(Some("https://evil.example.com"))]
    #[tokio::test]
    async fn invalid_issuer_does_not_consume_authorization_state(
        #[case] invalid_issuer: Option<&str>,
    ) {
        let client = RecordingOAuthHttpClient::with_responses(vec![http_response(
            200,
            serde_json::json!({
                "access_token": "access-token",
                "token_type": "bearer",
                "expires_in": 3600
            }),
        )]);
        let mut manager = AuthorizationManager::new_with_oauth_http_client(
            "https://mcp.example.com/mcp",
            Arc::new(client.clone()),
        )
        .await
        .unwrap();
        manager.set_metadata(AuthorizationMetadata {
            authorization_endpoint: "https://auth.example.com/authorize".to_string(),
            token_endpoint: "https://auth.example.com/token".to_string(),
            issuer: Some("https://auth.example.com".to_string()),
            ..Default::default()
        });
        manager.configure_client_id("test-client-id").unwrap();

        let pkce = PkceCodeVerifier::new("verifier".to_string());
        let csrf = CsrfToken::new("csrf".to_string());
        let state = StoredAuthorizationState::new_with_expected_issuer(
            &pkce,
            &csrf,
            Some("https://auth.example.com".to_string()),
            true,
        )
        .with_token_endpoint(Some("https://auth.example.com/token".to_string()));
        manager.state_store.save("csrf", state).await.unwrap();

        manager
            .exchange_code_for_token_with_issuer("forged-code", "csrf", invalid_issuer)
            .await
            .unwrap_err();

        assert!(
            manager.state_store.load("csrf").await.unwrap().is_some(),
            "issuer validation failures must leave state available for the legitimate callback"
        );
        assert!(
            client.requests().is_empty(),
            "issuer validation failures must not reach the token endpoint"
        );

        manager
            .exchange_code_for_token_with_issuer(
                "legitimate-code",
                "csrf",
                Some("https://auth.example.com"),
            )
            .await
            .unwrap();

        assert!(
            manager.state_store.load("csrf").await.unwrap().is_none(),
            "a valid callback must consume its one-time authorization state"
        );
        assert_eq!(client.requests().len(), 1);
    }

    #[tokio::test]
    async fn exchange_code_for_token_records_the_token_endpoint_when_metadata_has_no_issuer() {
        let client = RecordingOAuthHttpClient::with_responses(vec![http_response(
            200,
            serde_json::json!({
                "access_token": "access-token",
                "token_type": "bearer",
                "expires_in": 3600
            }),
        )]);
        let mut manager = AuthorizationManager::new_with_oauth_http_client(
            "https://mcp.example.com/mcp",
            Arc::new(client),
        )
        .await
        .unwrap();
        manager.set_metadata(auth_server_metadata(None));
        manager.configure_client_id("test-client-id").unwrap();
        let pkce = PkceCodeVerifier::new("verifier".to_string());
        let csrf = CsrfToken::new("csrf".to_string());
        let state = StoredAuthorizationState::new_with_expected_issuer(&pkce, &csrf, None, false)
            .with_token_endpoint(Some("https://auth.example.com/token".to_string()));
        manager.state_store.save("csrf", state).await.unwrap();

        manager
            .exchange_code_for_token("code", "csrf")
            .await
            .unwrap();

        let saved = manager.credential_store.load().await.unwrap().unwrap();
        assert_eq!(
            saved.issuer.as_deref(),
            Some("https://auth.example.com/token")
        );
    }

    // -- authorization state is completed by the client it was created for --

    #[rstest]
    #[case::same_origin(
        "https://auth.example.com/authorize",
        Some("https://auth.example.com"),
        "https://auth.example.com/token",
        true
    )]
    #[case::issuer_with_path(
        "https://auth.example.com/tenant/authorize",
        Some("https://auth.example.com/tenant/v2.0"),
        "https://auth.example.com/tenant/token",
        true
    )]
    #[case::token_endpoint_on_another_origin(
        "https://auth.example.com/authorize",
        Some("https://auth.example.com"),
        "https://tokens.example.com/token",
        true
    )]
    #[case::authorization_endpoint_on_another_origin(
        "https://login.example.com/authorize",
        Some("https://auth.example.com"),
        "https://auth.example.com/token",
        false
    )]
    #[case::other_port(
        "https://auth.example.com:8443/authorize",
        Some("https://auth.example.com"),
        "https://auth.example.com/token",
        false
    )]
    #[case::unparsable_issuer(
        "https://auth.example.com/authorize",
        Some("not a url"),
        "https://auth.example.com/token",
        false
    )]
    #[case::no_issuer_same_origin_as_token_endpoint(
        "https://auth.example.com/authorize",
        None,
        "https://auth.example.com/token",
        true
    )]
    #[case::no_issuer_other_origin_than_token_endpoint(
        "https://login.example.com/authorize",
        None,
        "https://auth.example.com/token",
        false
    )]
    fn authorization_endpoint_shares_origin_cases(
        #[case] authorization_endpoint: &str,
        #[case] issuer: Option<&str>,
        #[case] token_endpoint: &str,
        #[case] expected: bool,
    ) {
        assert_eq!(
            AuthorizationManager::authorization_endpoint_shares_origin(
                &Url::parse(authorization_endpoint).unwrap(),
                issuer,
                &Url::parse(token_endpoint).unwrap(),
            ),
            expected
        );
    }

    async fn authorize_with_metadata(
        metadata: AuthorizationMetadata,
        client: RecordingOAuthHttpClient,
    ) -> (AuthorizationManager, String) {
        let mut manager = AuthorizationManager::new_with_oauth_http_client(
            "https://mcp.example.com/mcp",
            Arc::new(client),
        )
        .await
        .unwrap();
        manager.set_metadata(metadata);
        manager.configure_client_id("test-client-id").unwrap();
        let state = state_parameter(&manager.get_authorization_url(&[]).await.unwrap());
        (manager, state)
    }

    fn token_response() -> HttpResponse {
        http_response(
            200,
            serde_json::json!({
                "access_token": "access-token",
                "token_type": "bearer",
                "expires_in": 3600
            }),
        )
    }

    fn cross_origin_authorization_metadata() -> AuthorizationMetadata {
        AuthorizationMetadata {
            authorization_endpoint: "https://login.example.org/authorize".to_string(),
            token_endpoint: "https://auth.example.com/token".to_string(),
            issuer: Some("https://auth.example.com".to_string()),
            ..Default::default()
        }
    }

    #[rstest]
    #[case::no_issuer_in_callback(None)]
    #[case::issuer_of_the_authorization_endpoint(Some("https://login.example.org"))]
    #[tokio::test]
    async fn code_from_another_origin_needs_the_issuer_in_the_callback(
        #[case] received_issuer: Option<&str>,
    ) {
        let client = RecordingOAuthHttpClient::with_responses(vec![token_response()]);
        let (manager, state) =
            authorize_with_metadata(cross_origin_authorization_metadata(), client.clone()).await;

        let stored_state = manager.state_store.load(&state).await.unwrap().unwrap();
        assert!(stored_state.require_issuer);

        manager
            .exchange_code_for_token_with_issuer("code", &state, received_issuer)
            .await
            .unwrap_err();
        assert!(
            client.requests().is_empty(),
            "the code must not reach the token endpoint"
        );
        assert!(manager.state_store.load(&state).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn exchange_code_for_token_without_issuer_refuses_code_from_another_origin() {
        let client = RecordingOAuthHttpClient::with_responses(vec![token_response()]);
        let (manager, state) =
            authorize_with_metadata(cross_origin_authorization_metadata(), client.clone()).await;

        let error = manager
            .exchange_code_for_token("code", &state)
            .await
            .unwrap_err();

        assert!(matches!(
            error,
            AuthError::AuthorizationServerMissingIssuer { expected_issuer }
                if expected_issuer == "https://auth.example.com"
        ));
        assert!(client.requests().is_empty());
    }

    #[tokio::test]
    async fn code_from_another_origin_is_exchanged_with_a_matching_issuer() {
        let client = RecordingOAuthHttpClient::with_responses(vec![token_response()]);
        let (manager, state) =
            authorize_with_metadata(cross_origin_authorization_metadata(), client.clone()).await;

        manager
            .exchange_code_for_token_with_issuer("code", &state, Some("https://auth.example.com"))
            .await
            .unwrap();

        assert_eq!(client.requests().len(), 1);
    }

    #[rstest]
    #[case::same_origin("https://auth.example.com/token")]
    #[case::token_endpoint_on_another_origin("https://tokens.example.com/token")]
    #[tokio::test]
    async fn code_from_the_issuer_origin_is_exchanged_without_an_issuer_in_the_callback(
        #[case] token_endpoint: &str,
    ) {
        let client = RecordingOAuthHttpClient::with_responses(vec![token_response()]);
        let (manager, state) = authorize_with_metadata(
            AuthorizationMetadata {
                authorization_endpoint: "https://auth.example.com/authorize".to_string(),
                token_endpoint: token_endpoint.to_string(),
                issuer: Some("https://auth.example.com".to_string()),
                ..Default::default()
            },
            client.clone(),
        )
        .await;

        let stored_state = manager.state_store.load(&state).await.unwrap().unwrap();
        assert!(!stored_state.require_issuer);

        manager
            .exchange_code_for_token("code", &state)
            .await
            .unwrap();
        assert_eq!(client.requests().len(), 1);
    }

    #[tokio::test]
    async fn code_from_another_origin_than_the_token_endpoint_is_refused_without_issuer_metadata() {
        let client = RecordingOAuthHttpClient::with_responses(vec![token_response()]);
        let (manager, state) = authorize_with_metadata(
            AuthorizationMetadata {
                authorization_endpoint: "https://login.example.org/authorize".to_string(),
                token_endpoint: "https://auth.example.com/token".to_string(),
                issuer: None,
                ..Default::default()
            },
            client.clone(),
        )
        .await;

        let error = manager
            .exchange_code_for_token("code", &state)
            .await
            .unwrap_err();

        assert!(
            matches!(error, AuthError::AuthorizationFailed(message) if message.contains("expected issuer was not recorded"))
        );
        assert!(client.requests().is_empty());
    }

    #[tokio::test]
    async fn metadata_set_after_configuration_keeps_the_callback_issuer_requirement() {
        let client = RecordingOAuthHttpClient::with_responses(vec![token_response()]);
        let mut manager = AuthorizationManager::new_with_oauth_http_client(
            "https://mcp.example.com/mcp",
            Arc::new(client.clone()),
        )
        .await
        .unwrap();
        manager.set_metadata(cross_origin_authorization_metadata());
        manager.configure_client_id("test-client-id").unwrap();
        manager.set_metadata(AuthorizationMetadata {
            authorization_endpoint: "https://login.example.org/authorize".to_string(),
            token_endpoint: "https://login.example.org/token".to_string(),
            issuer: Some("https://login.example.org".to_string()),
            ..Default::default()
        });

        let state = state_parameter(&manager.get_authorization_url(&[]).await.unwrap());
        let error = manager
            .exchange_code_for_token("code", &state)
            .await
            .unwrap_err();

        assert!(matches!(
            error,
            AuthError::AuthorizationServerMissingIssuer { expected_issuer }
                if expected_issuer == "https://auth.example.com"
        ));
        assert!(client.requests().is_empty());
    }

    #[tokio::test]
    async fn state_started_for_another_server_is_not_exchanged_after_reconfiguration() {
        let client = RecordingOAuthHttpClient::with_responses(vec![token_response()]);
        let (mut manager, state) = authorize_with_metadata(
            AuthorizationMetadata {
                authorization_endpoint: "https://login.example.org/authorize".to_string(),
                token_endpoint: "https://login.example.org/token".to_string(),
                issuer: Some("https://login.example.org".to_string()),
                ..Default::default()
            },
            client.clone(),
        )
        .await;
        manager.set_metadata(cross_origin_authorization_metadata());
        manager.configure_client_id("test-client-id").unwrap();

        let error = manager
            .exchange_code_for_token("code", &state)
            .await
            .unwrap_err();

        assert!(
            matches!(error, AuthError::AuthorizationFailed(message) if message.contains("Authorization was started for"))
        );
        assert!(client.requests().is_empty());
        assert!(manager.state_store.load(&state).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn state_without_the_callback_issuer_requirement_is_held_to_the_configured_client() {
        let client = RecordingOAuthHttpClient::with_responses(vec![token_response()]);
        let mut manager = AuthorizationManager::new_with_oauth_http_client(
            "https://mcp.example.com/mcp",
            Arc::new(client.clone()),
        )
        .await
        .unwrap();
        manager.set_metadata(cross_origin_authorization_metadata());
        manager.configure_client_id("test-client-id").unwrap();
        let pkce = PkceCodeVerifier::new("verifier".to_string());
        let csrf = CsrfToken::new("csrf".to_string());
        let state = StoredAuthorizationState::new_with_expected_issuer(
            &pkce,
            &csrf,
            Some("https://auth.example.com".to_string()),
            false,
        )
        .with_token_endpoint(Some("https://auth.example.com/token".to_string()));
        manager.state_store.save("csrf", state).await.unwrap();

        let error = manager
            .exchange_code_for_token("code", "csrf")
            .await
            .unwrap_err();

        assert!(matches!(
            error,
            AuthError::AuthorizationServerMissingIssuer { .. }
        ));
        assert!(client.requests().is_empty());

        manager
            .exchange_code_for_token_with_issuer("code", "csrf", Some("https://auth.example.com"))
            .await
            .unwrap();
        assert_eq!(client.requests().len(), 1);
    }

    #[rstest]
    #[case::set_before_configuration(true, Some("https://auth.example.com"))]
    #[case::set_after_configuration(false, Some("https://auth.example.com"))]
    #[case::no_issuer_in_metadata(true, None)]
    #[tokio::test]
    async fn allowing_a_missing_response_issuer_completes_a_callback_from_another_origin(
        #[case] before_configuration: bool,
        #[case] issuer: Option<&str>,
    ) {
        let client = RecordingOAuthHttpClient::with_responses(vec![token_response()]);
        let mut manager = AuthorizationManager::new_with_oauth_http_client(
            "https://mcp.example.com/mcp",
            Arc::new(client.clone()),
        )
        .await
        .unwrap();
        manager.set_metadata(AuthorizationMetadata {
            issuer: issuer.map(str::to_string),
            ..cross_origin_authorization_metadata()
        });
        if before_configuration {
            manager.set_allow_missing_response_issuer(true);
        }
        manager.configure_client_id("test-client-id").unwrap();
        if !before_configuration {
            manager.set_allow_missing_response_issuer(true);
        }

        let state = state_parameter(&manager.get_authorization_url(&[]).await.unwrap());
        manager
            .exchange_code_for_token("code", &state)
            .await
            .unwrap();

        assert_eq!(client.requests().len(), 1);
        assert!(manager.state_store.load(&state).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn allowing_a_missing_response_issuer_still_refuses_another_issuer() {
        let client = RecordingOAuthHttpClient::with_responses(vec![token_response()]);
        let mut manager = code_exchange_manager(
            &client,
            &InMemoryStateStore::new(),
            &InMemoryCredentialStore::new(),
            cross_origin_authorization_metadata(),
        )
        .await;
        manager.set_allow_missing_response_issuer(true);

        let state = state_parameter(&manager.get_authorization_url(&[]).await.unwrap());
        let error = manager
            .exchange_code_for_token_with_issuer("code", &state, Some("https://login.example.org"))
            .await
            .unwrap_err();

        assert!(matches!(
            error,
            AuthError::AuthorizationServerMismatch { expected_issuer, received_issuer }
                if expected_issuer == "https://auth.example.com"
                    && received_issuer == "https://login.example.org"
        ));
        assert!(client.requests().is_empty());
    }

    #[rstest]
    #[case::same_origin("https://auth.example.com/authorize")]
    #[case::another_origin("https://login.example.org/authorize")]
    #[tokio::test]
    async fn allowing_a_missing_response_issuer_does_not_relax_a_server_that_advertises_it(
        #[case] authorization_endpoint: &str,
    ) {
        let client = RecordingOAuthHttpClient::with_responses(vec![token_response()]);
        let mut manager = code_exchange_manager(
            &client,
            &InMemoryStateStore::new(),
            &InMemoryCredentialStore::new(),
            AuthorizationMetadata {
                authorization_endpoint: authorization_endpoint.to_string(),
                ..metadata_requiring_response_issuer(true)
            },
        )
        .await;
        manager.set_allow_missing_response_issuer(true);

        let state = state_parameter(&manager.get_authorization_url(&[]).await.unwrap());
        let error = manager
            .exchange_code_for_token("code", &state)
            .await
            .unwrap_err();

        assert!(matches!(
            error,
            AuthError::AuthorizationServerMissingIssuer { expected_issuer }
                if expected_issuer == "https://auth.example.com"
        ));
        assert!(client.requests().is_empty());
    }

    fn code_exchange_response() -> HttpResponse {
        http_response(
            200,
            serde_json::json!({
                "access_token": "access-token",
                "token_type": "bearer",
                "expires_in": 3600
            }),
        )
    }

    /// Metadata for another authorization server, at `https://other.example.com`.
    fn other_server_metadata(issuer: Option<&str>) -> AuthorizationMetadata {
        AuthorizationMetadata {
            authorization_endpoint: "https://other.example.com/authorize".to_string(),
            token_endpoint: "https://other.example.com/token".to_string(),
            issuer: issuer.map(str::to_string),
            ..Default::default()
        }
    }

    /// A manager for `https://mcp.example.com/mcp` whose client is configured
    /// from `metadata`.
    async fn code_exchange_manager(
        client: &RecordingOAuthHttpClient,
        state_store: &InMemoryStateStore,
        credential_store: &InMemoryCredentialStore,
        metadata: AuthorizationMetadata,
    ) -> AuthorizationManager {
        let mut manager = AuthorizationManager::new_with_oauth_http_client(
            "https://mcp.example.com/mcp",
            Arc::new(client.clone()),
        )
        .await
        .unwrap();
        manager.set_state_store(state_store.clone());
        manager.set_credential_store(credential_store.clone());
        manager.set_metadata(metadata);
        manager.configure_client_id("test-client-id").unwrap();
        manager
    }

    fn state_parameter(authorization_url: &str) -> String {
        Url::parse(authorization_url)
            .unwrap()
            .query_pairs()
            .find_map(|(key, value)| (key == "state").then(|| value.into_owned()))
            .expect("authorization URL should contain state")
    }

    fn metadata_requiring_response_issuer(required: bool) -> AuthorizationMetadata {
        let mut metadata = AuthorizationMetadata {
            authorization_endpoint: "https://auth.example.com/authorize".to_string(),
            token_endpoint: "https://auth.example.com/token".to_string(),
            issuer: Some("https://auth.example.com".to_string()),
            ..Default::default()
        };
        metadata.additional_fields.insert(
            "authorization_response_iss_parameter_supported".to_string(),
            serde_json::json!(required),
        );
        metadata
    }

    #[rstest]
    #[case::client_requires_it_and_later_metadata_does_not(true, false)]
    #[case::later_metadata_requires_it_and_client_does_not(false, true)]
    #[tokio::test]
    async fn authorization_url_records_whether_the_configured_client_requires_a_callback_issuer(
        #[case] client_requires: bool,
        #[case] later_metadata_requires: bool,
    ) {
        let client = RecordingOAuthHttpClient::with_responses(vec![code_exchange_response()]);
        let mut manager = code_exchange_manager(
            &client,
            &InMemoryStateStore::new(),
            &InMemoryCredentialStore::new(),
            metadata_requiring_response_issuer(client_requires),
        )
        .await;
        manager.set_metadata(metadata_requiring_response_issuer(later_metadata_requires));

        let url = manager.get_authorization_url(&[]).await.unwrap();
        let state = state_parameter(&url);
        let recorded = manager
            .state_store
            .load(&state)
            .await
            .unwrap()
            .unwrap()
            .require_issuer;
        let missing_issuer_refused = match manager
            .exchange_code_for_token_with_issuer("code", &state, None)
            .await
        {
            Ok(_) => false,
            Err(AuthError::AuthorizationServerMissingIssuer { .. }) => true,
            Err(error) => panic!("unexpected error: {error:?}"),
        };

        assert_eq!(
            (recorded, missing_issuer_refused),
            (client_requires, client_requires)
        );
    }

    #[rstest]
    #[case::query("https://auth.example.com/token?key=")]
    #[case::fragment("https://auth.example.com/token#")]
    #[case::userinfo_and_query("https://user:in-url-value@auth.example.com/token?key=")]
    #[tokio::test]
    async fn token_endpoint_is_reported_without_userinfo_query_and_fragment(
        #[case] token_endpoint: &str,
    ) {
        let metadata = |query: &str| AuthorizationMetadata {
            authorization_endpoint: "https://auth.example.com/authorize".to_string(),
            token_endpoint: format!("{token_endpoint}{query}"),
            issuer: Some("https://auth.example.com".to_string()),
            ..Default::default()
        };
        let state_store = InMemoryStateStore::new();
        let client = RecordingOAuthHttpClient::with_responses(vec![]);
        let mut managers = Vec::new();
        for query in ["first-value", "second-value"] {
            managers.push(
                code_exchange_manager(
                    &client,
                    &state_store,
                    &InMemoryCredentialStore::new(),
                    metadata(query),
                )
                .await,
            );
        }

        let url = managers[0].get_authorization_url(&[]).await.unwrap();
        let state = state_parameter(&url);
        let error = managers[1]
            .exchange_code_for_token("code", &state)
            .await
            .unwrap_err()
            .to_string();
        let debug = format!("{:?}", state_store.load(&state).await.unwrap().unwrap());

        assert_eq!(
            (
                error.as_str(),
                debug.contains(r#"token_endpoint: Some("https://auth.example.com/token")"#),
            ),
            (
                "OAuth authorization failed: Authorization was started for token endpoint https://auth.example.com/token with issuer https://auth.example.com, but this client is configured for token endpoint https://auth.example.com/token with issuer https://auth.example.com; the token endpoints differ in a part that is not shown",
                true,
            ),
            "debug: {debug}"
        );
        assert_eq!(requested_uris(&client), Vec::<String>::new());
    }

    fn legacy_fallback_metadata() -> AuthorizationMetadata {
        AuthorizationManager::legacy_authorization_metadata(
            &Url::parse("https://mcp.example.com/mcp").unwrap(),
        )
    }

    fn same_issuer_with_another_token_endpoint() -> AuthorizationMetadata {
        AuthorizationMetadata {
            token_endpoint: "https://auth.example.com/tenant/token".to_string(),
            ..auth_server_metadata(Some("https://auth.example.com"))
        }
    }

    fn another_issuer_with_the_same_token_endpoint() -> AuthorizationMetadata {
        AuthorizationMetadata {
            token_endpoint: "https://auth.example.com/token".to_string(),
            ..other_server_metadata(Some("https://other.example.com"))
        }
    }

    #[rstest]
    #[case::legacy_fallback_endpoints(
        auth_server_metadata(Some("https://auth.example.com")),
        legacy_fallback_metadata(),
        "OAuth authorization failed: Authorization was started for token endpoint https://auth.example.com/token with issuer https://auth.example.com, but this client is configured for token endpoint https://mcp.example.com/token with no issuer"
    )]
    #[case::a_different_issuer(
        auth_server_metadata(Some("https://auth.example.com")),
        other_server_metadata(Some("https://other.example.com")),
        "OAuth authorization failed: Authorization was started for token endpoint https://auth.example.com/token with issuer https://auth.example.com, but this client is configured for token endpoint https://other.example.com/token with issuer https://other.example.com"
    )]
    #[case::no_issuer_and_a_different_token_endpoint(
        auth_server_metadata(None),
        other_server_metadata(None),
        "OAuth authorization failed: Authorization was started for token endpoint https://auth.example.com/token with no issuer, but this client is configured for token endpoint https://other.example.com/token with no issuer"
    )]
    #[case::same_issuer_and_a_different_token_endpoint(
        auth_server_metadata(Some("https://auth.example.com")),
        same_issuer_with_another_token_endpoint(),
        "OAuth authorization failed: Authorization was started for token endpoint https://auth.example.com/token with issuer https://auth.example.com, but this client is configured for token endpoint https://auth.example.com/tenant/token with issuer https://auth.example.com"
    )]
    #[case::a_different_issuer_and_the_same_token_endpoint(
        auth_server_metadata(Some("https://auth.example.com")),
        another_issuer_with_the_same_token_endpoint(),
        "OAuth authorization failed: Authorization was started for token endpoint https://auth.example.com/token with issuer https://auth.example.com, but this client is configured for token endpoint https://auth.example.com/token with issuer https://other.example.com"
    )]
    #[case::an_issuer_the_state_does_not_record(
        auth_server_metadata(None),
        auth_server_metadata(Some("https://auth.example.com")),
        "OAuth authorization failed: Authorization was started for token endpoint https://auth.example.com/token with no issuer, but this client is configured for token endpoint https://auth.example.com/token with issuer https://auth.example.com"
    )]
    #[tokio::test]
    async fn exchange_code_for_token_requires_the_token_endpoint_the_authorization_started_with(
        #[case] started_with: AuthorizationMetadata,
        #[case] completed_with: AuthorizationMetadata,
        #[case] expected_error: &str,
    ) {
        let client = RecordingOAuthHttpClient::with_responses(vec![code_exchange_response()]);
        let state_store = InMemoryStateStore::new();
        let credential_store = InMemoryCredentialStore::new();
        let started =
            code_exchange_manager(&client, &state_store, &credential_store, started_with).await;
        let state = state_parameter(&started.get_authorization_url(&[]).await.unwrap());
        let other =
            code_exchange_manager(&client, &state_store, &credential_store, completed_with).await;

        let error = other
            .exchange_code_for_token("code", &state)
            .await
            .unwrap_err();

        assert_eq!(
            (
                error.to_string().as_str(),
                requested_uris(&client),
                state_store.load(&state).await.unwrap().is_some(),
                credential_store.load().await.unwrap().is_none(),
            ),
            (expected_error, vec![], true, true)
        );

        // the manager that started the authorization can still complete it
        started
            .exchange_code_for_token("code", &state)
            .await
            .unwrap();

        assert_eq!(
            (
                requested_uris(&client),
                state_store.load(&state).await.unwrap().is_none(),
                credential_store.load().await.unwrap().is_some(),
            ),
            (
                vec!["https://auth.example.com/token".to_string()],
                true,
                true
            )
        );
    }

    #[tokio::test]
    async fn exchange_code_for_token_sends_nothing_after_discovery_falls_back_to_legacy_endpoints()
    {
        let state_store = InMemoryStateStore::new();
        let credential_store = InMemoryCredentialStore::new();
        let mut responses = vec![challenge_response(
            r#"Bearer resource_metadata="/metadata""#,
        )];
        responses.extend(initial_scope_metadata_responses(None));
        responses.push(code_exchange_response());
        let first_client = RecordingOAuthHttpClient::with_responses(responses);
        let mut started = AuthorizationManager::new_with_oauth_http_client(
            "https://mcp.example.com/mcp",
            Arc::new(first_client.clone()),
        )
        .await
        .unwrap();
        started.set_state_store(state_store.clone());
        started.set_credential_store(credential_store.clone());
        let resolution = started.resolve_metadata().await.unwrap();
        started.set_metadata(resolution.metadata);
        started.configure_client_id("test-client-id").unwrap();
        let state = state_parameter(&started.get_authorization_url(&[]).await.unwrap());

        // a second manager runs discovery again and finds no metadata
        let second_client = RecordingOAuthHttpClient::with_responses(
            std::iter::repeat_with(|| empty_response(404))
                .take(32)
                .collect(),
        );
        let mut later = AuthorizationManager::new_with_oauth_http_client(
            "https://mcp.example.com/mcp",
            Arc::new(second_client.clone()),
        )
        .await
        .unwrap();
        later.set_state_store(state_store.clone());
        later.set_credential_store(credential_store.clone());
        let resolution = later.resolve_metadata().await.unwrap();
        let (source, token_endpoint) = (
            resolution.source,
            resolution.metadata.token_endpoint.clone(),
        );
        later.set_metadata(resolution.metadata);
        later.configure_client_id("test-client-id").unwrap();
        let discovery_requests = second_client.requests();

        assert_eq!(
            (source, token_endpoint.as_str()),
            (
                AuthorizationMetadataSource::LegacyEndpointFallback,
                "https://mcp.example.com/token"
            )
        );

        let result = later.exchange_code_for_token("code", &state).await;

        assert!(matches!(result, Err(AuthError::AuthorizationFailed(_))));
        // nothing was sent after discovery, and discovery itself sends no POST
        assert_eq!(second_client.requests(), discovery_requests);
        assert!(discovery_requests.iter().all(|r| r.method != "POST"));
        assert!(state_store.load(&state).await.unwrap().is_some());
        assert!(credential_store.load().await.unwrap().is_none());

        started
            .exchange_code_for_token("code", &state)
            .await
            .unwrap();

        assert_eq!(
            first_client.requests().last().map(|r| r.uri.clone()),
            Some("https://auth.example.com/token".to_string())
        );
    }

    #[tokio::test]
    async fn exchange_code_for_token_keeps_a_state_with_no_recorded_token_endpoint() {
        let client = RecordingOAuthHttpClient::with_responses(vec![code_exchange_response()]);
        let state_store = InMemoryStateStore::new();
        let credential_store = InMemoryCredentialStore::new();
        let manager = code_exchange_manager(
            &client,
            &state_store,
            &credential_store,
            auth_server_metadata(Some("https://auth.example.com")),
        )
        .await;
        let pkce = PkceCodeVerifier::new("verifier".to_string());
        let csrf = CsrfToken::new("csrf".to_string());
        let state = StoredAuthorizationState::new_with_expected_issuer(
            &pkce,
            &csrf,
            Some("https://auth.example.com".to_string()),
            false,
        );
        state_store.save("csrf", state).await.unwrap();

        let error = manager
            .exchange_code_for_token("code", "csrf")
            .await
            .unwrap_err();

        assert_eq!(
            (
                error.to_string().as_str(),
                requested_uris(&client),
                state_store.load("csrf").await.unwrap().is_some(),
                credential_store.load().await.unwrap().is_none(),
            ),
            (
                "OAuth authorization failed: Authorization state does not record the token endpoint it was started for; keep `StoredAuthorizationState::token_endpoint` in the `StateStore`, or start a new authorization",
                vec![],
                true,
                true
            )
        );
    }

    #[tokio::test]
    async fn authorization_url_records_the_token_endpoint_and_issuer_of_the_configured_client() {
        let client = RecordingOAuthHttpClient::with_responses(vec![code_exchange_response()]);
        let state_store = InMemoryStateStore::new();
        let credential_store = InMemoryCredentialStore::new();
        let mut manager = code_exchange_manager(
            &client,
            &state_store,
            &credential_store,
            auth_server_metadata(Some("https://auth.example.com")),
        )
        .await;
        // the client keeps the endpoints it was configured with
        manager.set_metadata(other_server_metadata(Some("https://other.example.com")));

        let authorization_url = manager.get_authorization_url(&[]).await.unwrap();
        let state = state_parameter(&authorization_url);
        let recorded = state_store.load(&state).await.unwrap().unwrap();
        manager
            .exchange_code_for_token("code", &state)
            .await
            .unwrap();

        assert_eq!(
            (
                authorization_url.starts_with("https://auth.example.com/authorize?"),
                recorded.token_endpoint.as_deref(),
                recorded.expected_issuer.as_deref(),
                requested_uris(&client),
                state_store.load(&state).await.unwrap().is_none(),
            ),
            (
                true,
                Some("https://auth.example.com/token"),
                Some("https://auth.example.com"),
                vec!["https://auth.example.com/token".to_string()],
                true
            )
        );
    }

    #[tokio::test]
    async fn exchange_code_for_token_is_refused_after_the_client_is_configured_for_another_server()
    {
        let client = RecordingOAuthHttpClient::with_responses(vec![code_exchange_response()]);
        let state_store = InMemoryStateStore::new();
        let credential_store = InMemoryCredentialStore::new();
        let mut manager = code_exchange_manager(
            &client,
            &state_store,
            &credential_store,
            auth_server_metadata(Some("https://auth.example.com")),
        )
        .await;
        let state = state_parameter(&manager.get_authorization_url(&[]).await.unwrap());
        manager.set_metadata(other_server_metadata(Some("https://other.example.com")));
        manager.configure_client_id("test-client-id").unwrap();

        let result = manager.exchange_code_for_token("code", &state).await;

        assert!(matches!(result, Err(AuthError::AuthorizationFailed(_))));
        assert_eq!(requested_uris(&client), Vec::<String>::new());
        assert!(state_store.load(&state).await.unwrap().is_some());
        assert!(credential_store.load().await.unwrap().is_none());
    }

    #[tokio::test]
    async fn exchange_code_for_token_checks_the_callback_issuer_before_the_configured_client() {
        let client = RecordingOAuthHttpClient::with_responses(vec![]);
        let state_store = InMemoryStateStore::new();
        let credential_store = InMemoryCredentialStore::new();
        let started = code_exchange_manager(
            &client,
            &state_store,
            &credential_store,
            auth_server_metadata(Some("https://auth.example.com")),
        )
        .await;
        let state = state_parameter(&started.get_authorization_url(&[]).await.unwrap());
        let other = code_exchange_manager(
            &client,
            &state_store,
            &credential_store,
            other_server_metadata(Some("https://other.example.com")),
        )
        .await;

        let error = other
            .exchange_code_for_token_with_issuer("code", &state, Some("https://third.example.com"))
            .await
            .unwrap_err();

        assert_eq!(
            error.to_string(),
            "Authorization server issuer mismatch: expected https://auth.example.com, received https://third.example.com"
        );
    }

    // -- scope management --

    #[test]
    fn compute_scope_union_adds_new_scopes() {
        let current = vec!["read".to_string(), "write".to_string()];
        let result = AuthorizationManager::compute_scope_union(&current, "admin delete");

        assert!(result.contains(&"read".to_string()));
        assert!(result.contains(&"write".to_string()));
        assert!(result.contains(&"admin".to_string()));
        assert!(result.contains(&"delete".to_string()));
        assert_eq!(result.len(), 4);
    }

    #[test]
    fn compute_scope_union_deduplicates() {
        let current = vec!["read".to_string(), "write".to_string()];
        let result = AuthorizationManager::compute_scope_union(&current, "read admin");

        assert!(result.contains(&"read".to_string()));
        assert!(result.contains(&"write".to_string()));
        assert!(result.contains(&"admin".to_string()));
        assert_eq!(result.len(), 3);
    }

    #[test]
    fn compute_scope_union_handles_empty_current() {
        let current: Vec<String> = vec![];
        let result = AuthorizationManager::compute_scope_union(&current, "read write");

        assert!(result.contains(&"read".to_string()));
        assert!(result.contains(&"write".to_string()));
        assert_eq!(result.len(), 2);
    }

    fn initial_scope_metadata_responses(resource_scopes: Option<&[&str]>) -> Vec<HttpResponse> {
        let mut resource_metadata = serde_json::json!({
            "resource": "https://mcp.example.com/mcp",
            "authorization_servers": ["https://auth.example.com"]
        });
        if let Some(scopes) = resource_scopes {
            resource_metadata["scopes_supported"] = serde_json::json!(scopes);
        }
        vec![
            http_response(200, resource_metadata),
            http_response(
                200,
                serde_json::json!({
                    "issuer": "https://auth.example.com",
                    "authorization_endpoint": "https://auth.example.com/authorize",
                    "token_endpoint": "https://auth.example.com/token",
                    "scopes_supported": ["admin"]
                }),
            ),
        ]
    }

    #[rstest]
    #[case::advertised_metadata(true, false)]
    #[case::redirected_resource(true, true)]
    #[case::scope_only(false, false)]
    #[tokio::test]
    async fn select_initial_scopes_prefers_resource_challenge(
        #[case] advertised_metadata: bool,
        #[case] redirected: bool,
    ) {
        let mut responses = Vec::new();
        if redirected {
            responses.push(redirect_response("/redirected-mcp"));
        }
        let challenge = if advertised_metadata {
            r#"Bearer resource_metadata="/metadata", scope="read read""#
        } else {
            r#"Bearer scope="read read""#
        };
        responses.push(challenge_response(challenge));
        responses.extend(initial_scope_metadata_responses(Some(&["read", "write"])));
        let mut manager = AuthorizationManager::new_with_oauth_http_client(
            "https://mcp.example.com/mcp",
            Arc::new(RecordingOAuthHttpClient::with_responses(responses)),
        )
        .await
        .unwrap();

        let resolution = manager.resolve_metadata().await.unwrap();
        manager.set_metadata(resolution.metadata);

        let scopes = manager.select_initial_scopes(&["default"]).await;
        assert_eq!(scopes, ["read"]);
    }

    async fn manager_with_later_metadata_challenge(
        initial_scope: Option<&str>,
    ) -> AuthorizationManager {
        let initial_response = match initial_scope {
            Some(scope) => challenge_response(&format!(r#"Bearer scope="{scope}""#)),
            None => empty_response(404),
        };
        let mut responses = vec![
            initial_response,
            challenge_response(r#"Bearer resource_metadata="/metadata", scope="metadata:read""#),
        ];
        responses.extend(initial_scope_metadata_responses(Some(&["read", "write"])));
        let mut manager = AuthorizationManager::new_with_oauth_http_client(
            "https://mcp.example.com/mcp",
            Arc::new(RecordingOAuthHttpClient::with_responses(responses)),
        )
        .await
        .unwrap();

        let resolution = manager.resolve_metadata().await.unwrap();
        manager.set_metadata(resolution.metadata);

        manager
    }

    #[rstest]
    #[case::initial_scope(Some("read"), vec!["read"])]
    #[case::no_initial_scope(None, vec!["read", "write"])]
    #[tokio::test]
    async fn select_initial_scopes_ignores_later_metadata_challenges(
        #[case] initial_scope: Option<&str>,
        #[case] expected: Vec<&str>,
    ) {
        let manager = manager_with_later_metadata_challenge(initial_scope).await;

        assert_eq!(manager.select_initial_scopes(&[]).await, expected);
    }

    #[rstest]
    #[case::initial_scope(Some("read"))]
    #[case::no_initial_scope(None)]
    #[tokio::test]
    async fn select_scopes_preserves_later_metadata_challenges(
        #[case] initial_scope: Option<&str>,
    ) {
        let manager = manager_with_later_metadata_challenge(initial_scope).await;

        assert!(
            manager
                .select_scopes(None, &[])
                .contains(&"metadata:read".to_string())
        );
    }

    #[tokio::test]
    async fn select_initial_scopes_preserves_reactive_scope_during_fallback() {
        let mut responses = vec![challenge_response(
            r#"Bearer resource_metadata="/metadata", scope="probe:read""#,
        )];
        responses.extend(initial_scope_metadata_responses(Some(&["read", "write"])));
        let mut manager = AuthorizationManager::new_with_oauth_http_client(
            "https://mcp.example.com/mcp",
            Arc::new(RecordingOAuthHttpClient::with_responses(responses)),
        )
        .await
        .unwrap();

        let resolution = manager
            .resolve_metadata_from_challenge(Some(r#"Bearer scope="read""#))
            .await
            .unwrap();
        manager.set_metadata(resolution.metadata);

        assert_eq!(manager.select_initial_scopes(&[]).await, ["read"]);
    }

    #[rstest]
    #[case::challenge(&["read", "read"], &["write"], &["admin"], &["default"], &["read"])]
    #[case::resource(&[], &["read", "read"], &["admin"], &["default"], &["read"])]
    #[case::defaults_ignore_authorization_server(&[], &[], &["admin", "admin"], &["default"], &["default"])]
    #[case::authorization_server_ignored(&[], &[], &["admin"], &[], &[])]
    #[case::defaults(&[], &[], &[], &["default", "default"], &["default"])]
    #[case::empty(&[], &[], &[], &[], &[])]
    #[case::offline_access(&["read"], &["write"], &["offline_access"], &[], &["read", "offline_access"])]
    #[case::offline_access_without_selected_scopes(&[], &[], &["admin", "offline_access"], &[], &[])]
    #[case::defaults_with_offline_access(&[], &[], &["admin", "offline_access"], &["default", "default"], &["default", "offline_access"])]
    #[tokio::test]
    async fn select_initial_scopes_uses_fallbacks_and_preserves_refresh_support(
        #[case] challenge: &[&str],
        #[case] resource: &[&str],
        #[case] authorization_server: &[&str],
        #[case] defaults: &[&str],
        #[case] expected: &[&str],
    ) {
        let strings = |scopes: &[&str]| scopes.iter().map(|scope| (*scope).to_string()).collect();
        let manager = manager_with_metadata(Some(AuthorizationMetadata {
            scopes_supported: Some(strings(authorization_server)),
            ..Default::default()
        }))
        .await;
        *manager.initial_scopes.write().await = InitialScopeState {
            challenge_scopes: Some(strings(challenge)),
            resource_scopes: strings(resource),
        };
        *manager.current_scopes.write().await = vec!["previous".to_string()];

        assert_eq!(manager.select_initial_scopes(defaults).await, expected);
    }

    #[rstest]
    #[case::challenge(Some("read"), Some(&["read", "write"][..]), &["read"], &["read", "write"])]
    #[case::missing_resource_scopes(None, None, &["read", "write"], &[])]
    #[case::empty_resource_scopes(None, Some(&[][..]), &["read", "write"], &[])]
    #[tokio::test]
    async fn select_initial_scopes_resets_on_repeated_discovery(
        #[case] initial_scope: Option<&str>,
        #[case] resource_scopes: Option<&[&str]>,
        #[case] first_expected: &[&str],
        #[case] second_expected: &[&str],
    ) {
        let mut challenge = r#"Bearer resource_metadata="/metadata""#.to_string();
        if let Some(scope) = initial_scope {
            challenge.push_str(&format!(r#", scope="{scope}""#));
        }
        let mut responses = vec![challenge_response(&challenge)];
        responses.extend(initial_scope_metadata_responses(Some(&["read", "write"])));
        responses.push(challenge_response(
            r#"Bearer resource_metadata="/metadata""#,
        ));
        responses.extend(initial_scope_metadata_responses(resource_scopes));
        let mut manager = AuthorizationManager::new_with_oauth_http_client(
            "https://mcp.example.com/mcp",
            Arc::new(RecordingOAuthHttpClient::with_responses(responses)),
        )
        .await
        .unwrap();

        for expected in [first_expected, second_expected] {
            let resolution = manager.resolve_metadata().await.unwrap();
            manager.set_metadata(resolution.metadata);
            assert_eq!(manager.select_initial_scopes(&[]).await, expected);
        }
        assert_eq!(manager.select_scopes(None, &[]), ["read", "write"]);
    }

    #[rstest]
    #[case::with_scope(
        r#"Bearer resource_metadata="/metadata", scope="read""#,
        vec!["read"]
    )]
    #[case::without_scope(
        r#"Bearer resource_metadata="/metadata""#,
        vec!["read", "write"]
    )]
    #[tokio::test]
    async fn select_initial_scopes_matches_discovery_challenge_header(
        #[case] selected_challenge: &str,
        #[case] expected: Vec<&str>,
    ) {
        let mut responses = vec![
            oauth2::http::Response::builder()
                .status(401)
                .header("www-authenticate", r#"Bearer scope="unrelated""#)
                .header("www-authenticate", selected_challenge)
                .header(
                    "www-authenticate",
                    r#"Bearer resource_metadata="/other-metadata", scope="admin""#,
                )
                .body(Vec::new())
                .unwrap(),
        ];
        responses.extend(initial_scope_metadata_responses(Some(&["read", "write"])));
        let client = RecordingOAuthHttpClient::with_responses(responses);
        let mut manager = AuthorizationManager::new_with_oauth_http_client(
            "https://mcp.example.com/mcp",
            Arc::new(client.clone()),
        )
        .await
        .unwrap();

        let resolution = manager.resolve_metadata().await.unwrap();
        manager.set_metadata(resolution.metadata);

        assert_eq!(manager.select_initial_scopes(&[]).await, expected);
        assert_eq!(client.requests()[1].uri, "https://mcp.example.com/metadata");
    }

    // -- SEP-2207: offline_access --

    #[tokio::test]
    async fn select_scopes_adds_offline_access_when_as_supports_it() {
        let mgr = manager_with_metadata(Some(AuthorizationMetadata {
            authorization_endpoint: "http://localhost/authorize".to_string(),
            token_endpoint: "http://localhost/token".to_string(),
            scopes_supported: Some(vec!["profile".to_string(), "offline_access".to_string()]),
            ..Default::default()
        }))
        .await;
        *mgr.resource_scopes.write().await = vec!["profile".to_string()];

        let scopes = mgr.select_scopes(None, &[]);
        assert!(
            scopes.contains(&"offline_access".to_string()),
            "offline_access should be added when AS supports it"
        );
        assert!(scopes.contains(&"profile".to_string()));
    }

    #[tokio::test]
    async fn select_scopes_does_not_add_offline_access_when_as_does_not_support_it() {
        let mgr = manager_with_metadata(Some(AuthorizationMetadata {
            authorization_endpoint: "http://localhost/authorize".to_string(),
            token_endpoint: "http://localhost/token".to_string(),
            scopes_supported: Some(vec!["profile".to_string(), "email".to_string()]),
            ..Default::default()
        }))
        .await;
        *mgr.resource_scopes.write().await = vec!["profile".to_string()];

        let scopes = mgr.select_scopes(None, &[]);
        assert!(
            !scopes.contains(&"offline_access".to_string()),
            "offline_access should not be added when AS does not support it"
        );
    }

    #[tokio::test]
    async fn select_scopes_falls_back_to_defaults() {
        let mgr = manager_with_metadata(Some(AuthorizationMetadata {
            authorization_endpoint: "http://localhost/authorize".to_string(),
            token_endpoint: "http://localhost/token".to_string(),
            scopes_supported: None,
            ..Default::default()
        }))
        .await;

        let scopes = mgr.select_scopes(None, &["default_scope"]);
        assert_eq!(scopes, vec!["default_scope".to_string()]);
    }

    #[tokio::test]
    async fn select_scopes_does_not_duplicate_offline_access() {
        let mgr = manager_with_metadata(Some(AuthorizationMetadata {
            authorization_endpoint: "http://localhost/authorize".to_string(),
            token_endpoint: "http://localhost/token".to_string(),
            scopes_supported: Some(vec!["profile".to_string(), "offline_access".to_string()]),
            ..Default::default()
        }))
        .await;

        // When AS metadata is the scope source and already contains offline_access,
        // it should appear exactly once.
        let scopes = mgr.select_scopes(None, &[]);
        let count = scopes.iter().filter(|s| *s == "offline_access").count();
        assert_eq!(count, 1, "offline_access should not be duplicated");
    }

    #[tokio::test]
    async fn select_scopes_adds_offline_access_to_www_authenticate_scopes() {
        let mgr = manager_with_metadata(Some(AuthorizationMetadata {
            authorization_endpoint: "http://localhost/authorize".to_string(),
            token_endpoint: "http://localhost/token".to_string(),
            scopes_supported: Some(vec!["profile".to_string(), "offline_access".to_string()]),
            ..Default::default()
        }))
        .await;
        *mgr.www_auth_scopes.write().await = vec!["profile".to_string()];

        let scopes = mgr.select_scopes(None, &[]);
        assert!(scopes.contains(&"offline_access".to_string()));
        assert!(scopes.contains(&"profile".to_string()));
    }

    #[tokio::test]
    async fn select_scopes_adds_offline_access_to_www_authenticate_argument() {
        let mgr = manager_with_metadata(Some(AuthorizationMetadata {
            authorization_endpoint: "http://localhost/authorize".to_string(),
            token_endpoint: "http://localhost/token".to_string(),
            scopes_supported: Some(vec!["profile".to_string(), "offline_access".to_string()]),
            ..Default::default()
        }))
        .await;

        let scopes = mgr.select_scopes(Some("profile email"), &[]);
        assert!(scopes.contains(&"offline_access".to_string()));
        assert!(scopes.contains(&"profile".to_string()));
        assert!(scopes.contains(&"email".to_string()));
    }

    // -- SEP-2350: client-side scope accumulation in step-up authorization --

    #[tokio::test]
    async fn select_scopes_unions_challenge_with_previously_requested() {
        let mgr = manager_with_metadata(None).await;
        *mgr.current_scopes.write().await = vec!["read".to_string()];

        let scopes = mgr.select_scopes(Some("write"), &[]);

        assert_eq!(scopes, vec!["read".to_string(), "write".to_string()]);
    }

    #[tokio::test]
    async fn select_scopes_does_not_replace_previously_requested_with_challenge() {
        let mgr = manager_with_metadata(None).await;
        *mgr.current_scopes.write().await = vec!["read".to_string(), "profile".to_string()];

        let scopes = mgr.select_scopes(Some("write"), &[]);

        assert!(scopes.contains(&"read".to_string()));
        assert!(scopes.contains(&"profile".to_string()));
        assert!(scopes.contains(&"write".to_string()));
    }

    #[tokio::test]
    async fn select_scopes_accumulates_across_multiple_step_up_rounds() {
        let mgr = manager_with_metadata(None).await;
        *mgr.current_scopes.write().await = vec!["read".to_string()];

        // round one: server challenges for "write"
        let round_one = mgr.select_scopes(Some("write"), &[]);
        assert_eq!(round_one, vec!["read".to_string(), "write".to_string()]);
        *mgr.current_scopes.write().await = round_one;

        // round two: server challenges for "admin", earlier scopes are retained
        let round_two = mgr.select_scopes(Some("admin"), &[]);
        assert_eq!(
            round_two,
            vec!["read".to_string(), "write".to_string(), "admin".to_string()]
        );
    }

    #[tokio::test]
    async fn select_scopes_deduplicates_challenge_already_requested() {
        let mgr = manager_with_metadata(None).await;
        *mgr.current_scopes.write().await = vec!["read".to_string(), "write".to_string()];

        let scopes = mgr.select_scopes(Some("write admin"), &[]);

        assert_eq!(
            scopes,
            vec!["read".to_string(), "write".to_string(), "admin".to_string()]
        );
    }

    #[tokio::test]
    async fn select_scopes_unions_resource_metadata_as_operational_requirement() {
        let mgr = manager_with_metadata(None).await;
        *mgr.current_scopes.write().await = vec!["read".to_string()];
        *mgr.resource_scopes.write().await = vec!["profile".to_string()];

        let scopes = mgr.select_scopes(Some("write"), &[]);

        assert!(scopes.contains(&"read".to_string()));
        assert!(scopes.contains(&"write".to_string()));
        assert!(scopes.contains(&"profile".to_string()));
    }

    #[test]
    fn resolve_granted_scopes_uses_requested_when_response_omits_scope() {
        let granted = AuthorizationManager::resolve_granted_scopes(
            None,
            &["read".to_string(), "write".to_string()],
            &["read".to_string()],
        );

        assert_eq!(granted, vec!["read".to_string(), "write".to_string()]);
    }

    #[test]
    fn resolve_granted_scopes_honors_explicit_server_downgrade() {
        let granted = AuthorizationManager::resolve_granted_scopes(
            Some(vec!["read".to_string()]),
            &["read".to_string(), "write".to_string()],
            &["read".to_string()],
        );

        assert_eq!(granted, vec!["read".to_string()]);
    }

    #[test]
    fn resolve_granted_scopes_falls_back_to_current_when_nothing_requested() {
        let granted =
            AuthorizationManager::resolve_granted_scopes(None, &[], &["read".to_string()]);

        assert_eq!(granted, vec!["read".to_string()]);
    }

    #[tokio::test]
    async fn add_offline_access_if_supported_works_with_explicit_scopes() {
        let mgr = manager_with_metadata(Some(AuthorizationMetadata {
            authorization_endpoint: "http://localhost/authorize".to_string(),
            token_endpoint: "http://localhost/token".to_string(),
            scopes_supported: Some(vec!["profile".to_string(), "offline_access".to_string()]),
            ..Default::default()
        }))
        .await;

        let mut explicit = vec!["read".to_string(), "write".to_string()];
        mgr.add_offline_access_if_supported(&mut explicit);
        assert!(explicit.contains(&"offline_access".to_string()));
    }

    #[tokio::test]
    async fn add_offline_access_if_supported_skips_empty_scopes() {
        let mgr = manager_with_metadata(Some(AuthorizationMetadata {
            authorization_endpoint: "http://localhost/authorize".to_string(),
            token_endpoint: "http://localhost/token".to_string(),
            scopes_supported: Some(vec!["profile".to_string(), "offline_access".to_string()]),
            ..Default::default()
        }))
        .await;

        let mut empty: Vec<String> = vec![];
        mgr.add_offline_access_if_supported(&mut empty);
        assert!(
            empty.is_empty(),
            "offline_access should not be the only scope"
        );
    }

    #[tokio::test]
    async fn scope_upgrade_adds_offline_access_when_as_supports_it() {
        let mut mgr = manager_with_metadata(Some(AuthorizationMetadata {
            authorization_endpoint: "http://localhost/authorize".to_string(),
            token_endpoint: "http://localhost/token".to_string(),
            scopes_supported: Some(vec!["profile".to_string(), "offline_access".to_string()]),
            ..Default::default()
        }))
        .await;
        mgr.configure_client_id("my-client").unwrap();
        *mgr.current_scopes.write().await = vec!["profile".to_string()];

        let auth_url = mgr.request_scope_upgrade("email").await.unwrap();
        let parsed = Url::parse(&auth_url).unwrap();
        let scope = parsed
            .query_pairs()
            .find_map(|(key, value)| (key == "scope").then(|| value.into_owned()))
            .expect("scope should be present");
        let mut scope_parts: Vec<&str> = scope.split_whitespace().collect();
        scope_parts.sort_unstable();
        assert_eq!(scope_parts, vec!["email", "offline_access", "profile"]);
    }

    #[test]
    fn scope_upgrade_config_default_values() {
        let config = ScopeUpgradeConfig::default();
        assert_eq!(config.max_upgrade_attempts, 3);
        assert!(config.auto_upgrade);
    }

    #[tokio::test]
    async fn authorization_manager_tracks_scope_upgrade_attempts() {
        let manager = AuthorizationManager::new("http://localhost").await.unwrap();

        assert_eq!(manager.get_scope_upgrade_attempts().await, 0);

        *manager.scope_upgrade_attempts.write().await = 2;
        assert_eq!(manager.get_scope_upgrade_attempts().await, 2);

        manager.reset_scope_upgrade_attempts().await;
        assert_eq!(manager.get_scope_upgrade_attempts().await, 0);
    }

    #[tokio::test]
    async fn authorization_manager_can_attempt_scope_upgrade_respects_config() {
        let mut manager = AuthorizationManager::new("http://localhost").await.unwrap();

        assert!(manager.can_attempt_scope_upgrade().await);

        manager.set_scope_upgrade_config(ScopeUpgradeConfig {
            max_upgrade_attempts: 3,
            auto_upgrade: false,
        });
        assert!(!manager.can_attempt_scope_upgrade().await);

        manager.set_scope_upgrade_config(ScopeUpgradeConfig {
            max_upgrade_attempts: 2,
            auto_upgrade: true,
        });
        *manager.scope_upgrade_attempts.write().await = 2;
        assert!(!manager.can_attempt_scope_upgrade().await);

        *manager.scope_upgrade_attempts.write().await = 1;
        assert!(manager.can_attempt_scope_upgrade().await);
    }

    // -- get_access_token --

    use super::{OAuthTokenResponse, StoredCredentials};

    fn make_token_response(access_token: &str, expires_in_secs: Option<u64>) -> OAuthTokenResponse {
        use oauth2::{AccessToken, basic::BasicTokenType};
        let mut resp = OAuthTokenResponse::new(
            AccessToken::new(access_token.to_string()),
            BasicTokenType::Bearer,
            VendorExtraTokenFields {
                ..Default::default()
            },
        );
        if let Some(secs) = expires_in_secs {
            resp.set_expires_in(Some(&std::time::Duration::from_secs(secs)));
        }
        resp
    }

    #[tokio::test]
    async fn get_access_token_returns_error_when_no_credentials() {
        let manager = AuthorizationManager::new("http://localhost").await.unwrap();
        let err = manager.get_access_token().await.unwrap_err();
        assert!(matches!(err, AuthError::AuthorizationRequired));
    }

    #[tokio::test]
    async fn get_access_token_returns_token_when_not_expired() {
        let manager = AuthorizationManager::new("http://localhost").await.unwrap();
        let stored = StoredCredentials {
            client_id: "test".to_string(),
            token_response: Some(make_token_response("my-access-token", Some(3600))),
            granted_scopes: vec![],
            token_received_at: Some(AuthorizationManager::now_epoch_secs()),
            issuer: None,
        };
        manager.credential_store.save(stored).await.unwrap();

        let token = manager.get_access_token().await.unwrap();
        assert_eq!(token, "my-access-token");
    }

    #[tokio::test]
    async fn get_access_token_requires_reauth_when_expired_and_no_refresh_token() {
        let mut manager = manager_with_metadata(None).await;
        manager.configure_client(test_client_config()).unwrap();

        let stored = StoredCredentials {
            client_id: "my-client".to_string(),
            token_response: Some(make_token_response("stale-token", Some(3600))),
            granted_scopes: vec![],
            token_received_at: Some(AuthorizationManager::now_epoch_secs() - 7200),
            issuer: None,
        };
        manager.credential_store.save(stored).await.unwrap();

        let err = manager.get_access_token().await.unwrap_err();
        assert!(
            matches!(err, AuthError::AuthorizationRequired),
            "expected AuthorizationRequired when token is expired and refresh is impossible, got: {err:?}"
        );
    }

    #[tokio::test]
    async fn get_access_token_returns_token_without_expiry_info() {
        let manager = AuthorizationManager::new("http://localhost").await.unwrap();
        let stored = StoredCredentials {
            client_id: "test".to_string(),
            token_response: Some(make_token_response("no-expiry-token", None)),
            granted_scopes: vec![],
            token_received_at: None,
            issuer: None,
        };
        manager.credential_store.save(stored).await.unwrap();

        let token = manager.get_access_token().await.unwrap();
        assert_eq!(token, "no-expiry-token");
    }

    #[tokio::test]
    async fn get_access_token_requires_reauth_when_within_refresh_buffer() {
        let mut manager = manager_with_metadata(None).await;
        manager.configure_client(test_client_config()).unwrap();

        let stored = StoredCredentials {
            client_id: "my-client".to_string(),
            token_response: Some(make_token_response("almost-expired", Some(3600))),
            granted_scopes: vec![],
            token_received_at: Some(AuthorizationManager::now_epoch_secs() - 3590),
            issuer: None,
        };
        manager.credential_store.save(stored).await.unwrap();

        let err = manager.get_access_token().await.unwrap_err();
        assert!(
            matches!(err, AuthError::AuthorizationRequired),
            "expected AuthorizationRequired when token is within refresh buffer, got: {err:?}"
        );
    }

    const SHORT_LIVED_NOW: u64 = 1_000_000;

    async fn short_lived_token_manager(expires_in: u64, age_secs: u64) -> AuthorizationManager {
        let mut manager = manager_with_metadata(None).await;
        manager.configure_client(test_client_config()).unwrap();
        let stored = StoredCredentials {
            client_id: "my-client".to_string(),
            token_response: Some(make_token_response("short-lived", Some(expires_in))),
            granted_scopes: vec![],
            token_received_at: Some(SHORT_LIVED_NOW - age_secs),
            issuer: Some("http://localhost/token".into()),
        };
        manager.credential_store.save(stored).await.unwrap();
        manager
    }

    #[tokio::test]
    async fn get_access_token_samples_clock_after_credential_load() {
        use std::sync::atomic::{AtomicU64, Ordering};

        struct ClockAdvancingStore {
            credentials: StoredCredentials,
            clock: Arc<AtomicU64>,
            after_load: u64,
        }

        #[async_trait::async_trait]
        impl CredentialStore for ClockAdvancingStore {
            async fn load(&self) -> Result<Option<StoredCredentials>, AuthError> {
                tokio::task::yield_now().await;
                self.clock.store(self.after_load, Ordering::SeqCst);
                Ok(Some(self.credentials.clone()))
            }

            async fn save(&self, _: StoredCredentials) -> Result<(), AuthError> {
                unreachable!("these credentials have no refresh token")
            }

            async fn clear(&self) -> Result<(), AuthError> {
                unreachable!("these credentials have no refresh token")
            }
        }

        // Cross both an expiry boundary and the half-lifetime refresh boundary.
        for (lifetime, age_before_load, age_after_load) in [(1, 0, 1), (2, 1, 2), (20, 10, 11)] {
            let mut manager = short_lived_token_manager(lifetime, 0).await;
            let credentials = manager.credential_store.load().await.unwrap().unwrap();
            let clock = Arc::new(AtomicU64::new(SHORT_LIVED_NOW + age_before_load));
            manager.set_credential_store(ClockAdvancingStore {
                credentials,
                clock: Arc::clone(&clock),
                after_load: SHORT_LIVED_NOW + age_after_load,
            });

            let result = manager
                .get_access_token_with_clock(|| clock.load(Ordering::SeqCst))
                .await;
            assert!(
                matches!(result, Err(AuthError::AuthorizationRequired)),
                "lifetime={lifetime}, age before={age_before_load}, age after={age_after_load}: {result:?}"
            );
        }
    }

    #[tokio::test]
    async fn get_access_token_returns_short_lived_token_without_refreshing() {
        let manager = short_lived_token_manager(20, 0).await;
        assert_eq!(
            manager.get_access_token_at(SHORT_LIVED_NOW).await.unwrap(),
            "short-lived"
        );
    }

    #[tokio::test]
    async fn get_access_token_requires_reauth_when_short_lived_token_expired() {
        let manager = short_lived_token_manager(20, 25).await;
        let err = manager
            .get_access_token_at(SHORT_LIVED_NOW)
            .await
            .unwrap_err();
        assert!(
            matches!(err, AuthError::AuthorizationRequired),
            "got: {err:?}"
        );
    }

    #[tokio::test]
    async fn get_access_token_requires_reauth_when_one_second_token_expired() {
        let manager = short_lived_token_manager(1, 5).await;
        let err = manager
            .get_access_token_at(SHORT_LIVED_NOW)
            .await
            .unwrap_err();
        assert!(
            matches!(err, AuthError::AuthorizationRequired),
            "got: {err:?}"
        );
    }

    #[tokio::test]
    async fn get_access_token_requires_reauth_when_short_lived_token_inside_half_lifetime_buffer() {
        let manager = short_lived_token_manager(20, 11).await;
        let err = manager
            .get_access_token_at(SHORT_LIVED_NOW)
            .await
            .unwrap_err();
        assert!(
            matches!(err, AuthError::AuthorizationRequired),
            "got: {err:?}"
        );
    }

    #[tokio::test]
    async fn get_access_token_returns_short_lived_token_at_half_lifetime_boundary() {
        let manager = short_lived_token_manager(20, 10).await;
        assert_eq!(
            manager.get_access_token_at(SHORT_LIVED_NOW).await.unwrap(),
            "short-lived"
        );
    }

    #[tokio::test]
    async fn get_access_token_two_second_token_valid_until_lifetime_elapses() {
        for age in [0, 1] {
            let manager = short_lived_token_manager(2, age).await;
            assert_eq!(
                manager.get_access_token_at(SHORT_LIVED_NOW).await.unwrap(),
                "short-lived"
            );
        }
        let manager = short_lived_token_manager(2, 2).await;
        let err = manager
            .get_access_token_at(SHORT_LIVED_NOW)
            .await
            .unwrap_err();
        assert!(
            matches!(err, AuthError::AuthorizationRequired),
            "got: {err:?}"
        );
    }

    async fn manager_with_counting_refresh_endpoint(
        issued_expires_in: u64,
        stored_expires_in: u64,
        stored_age_secs: u64,
    ) -> (
        AuthorizationManager,
        std::sync::Arc<std::sync::atomic::AtomicUsize>,
    ) {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        use axum::{Router, body::Body, http::Response, routing::post};

        let hits = Arc::new(AtomicUsize::new(0));
        let handler_hits = Arc::clone(&hits);
        let app = Router::new().route(
            "/token",
            post(move || {
                let hits = Arc::clone(&handler_hits);
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    Response::builder()
                        .status(200)
                        .header("content-type", "application/json")
                        .body(Body::from(
                            serde_json::json!({
                                "access_token": "new-token",
                                "token_type": "Bearer",
                                "expires_in": issued_expires_in,
                                "refresh_token": "new-refresh-token",
                            })
                            .to_string(),
                        ))
                        .unwrap()
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let mut manager = manager_with_metadata(Some(AuthorizationMetadata {
            authorization_endpoint: format!("http://{addr}/authorize"),
            token_endpoint: format!("http://{addr}/token"),
            ..Default::default()
        }))
        .await;
        manager.configure_client(test_client_config()).unwrap();
        let mut stored_token = make_token_response("old-token", Some(stored_expires_in));
        stored_token.set_refresh_token(Some(oauth2::RefreshToken::new(
            "my-refresh-token".to_string(),
        )));
        manager
            .credential_store
            .save(StoredCredentials {
                client_id: "my-client".to_string(),
                token_response: Some(stored_token),
                granted_scopes: vec![],
                token_received_at: Some(AuthorizationManager::now_epoch_secs() - stored_age_secs),
                issuer: Some(format!("http://{addr}/token")),
            })
            .await
            .unwrap();
        (manager, hits)
    }

    #[tokio::test]
    async fn get_access_token_refreshes_once_for_short_lived_tokens() {
        let (manager, hits) = manager_with_counting_refresh_endpoint(20, 20, 25).await;

        assert_eq!(manager.get_access_token().await.unwrap(), "new-token");
        assert_eq!(manager.get_access_token().await.unwrap(), "new-token");
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn get_access_token_refreshes_expired_one_second_token() {
        let (manager, hits) = manager_with_counting_refresh_endpoint(1, 1, 5).await;

        assert_eq!(manager.get_access_token().await.unwrap(), "new-token");
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn get_access_token_propagates_internal_errors() {
        let manager = AuthorizationManager::new("http://localhost").await.unwrap();
        let stored = StoredCredentials {
            client_id: "test".to_string(),
            token_response: Some(make_token_response("stale-token", Some(3600))),
            granted_scopes: vec![],
            token_received_at: Some(AuthorizationManager::now_epoch_secs() - 7200),
            issuer: None,
        };
        manager.credential_store.save(stored).await.unwrap();

        let err = manager.get_access_token().await.unwrap_err();
        assert!(
            matches!(err, AuthError::InternalError(_)),
            "expected InternalError when OAuth client is not configured, got: {err:?}"
        );
    }

    // -- ClientRegistrationRequest serialization --

    #[test]
    fn client_registration_request_includes_scope_when_present() {
        let req = super::ClientRegistrationRequest {
            client_name: "test".to_string(),
            redirect_uris: vec!["http://localhost/callback".to_string()],
            grant_types: vec!["authorization_code".to_string()],
            token_endpoint_auth_method: "none".to_string(),
            response_types: vec!["code".to_string()],
            scope: Some("read write".to_string()),
            application_type: None,
        };
        let json = serde_json::to_value(&req).unwrap();
        assert_eq!(json["scope"], "read write");
    }

    #[test]
    fn client_registration_request_omits_scope_when_none() {
        let req = super::ClientRegistrationRequest {
            client_name: "test".to_string(),
            redirect_uris: vec!["http://localhost/callback".to_string()],
            grant_types: vec!["authorization_code".to_string()],
            token_endpoint_auth_method: "none".to_string(),
            response_types: vec!["code".to_string()],
            scope: None,
            application_type: None,
        };
        let json = serde_json::to_value(&req).unwrap();
        assert!(!json.as_object().unwrap().contains_key("scope"));
    }

    // -- ClientRegistrationRequest application_type (SEP-837) --

    #[test]
    fn client_registration_request_includes_application_type_when_present() {
        let req = super::ClientRegistrationRequest {
            client_name: "test".to_string(),
            redirect_uris: vec!["http://localhost/callback".to_string()],
            grant_types: vec!["authorization_code".to_string()],
            token_endpoint_auth_method: "none".to_string(),
            response_types: vec!["code".to_string()],
            scope: None,
            application_type: Some("native".to_string()),
        };
        let json = serde_json::to_value(&req).unwrap();
        assert_eq!(json["application_type"], "native");
    }

    #[test]
    fn client_registration_request_omits_application_type_when_none() {
        let req = super::ClientRegistrationRequest {
            client_name: "test".to_string(),
            redirect_uris: vec!["http://localhost/callback".to_string()],
            grant_types: vec!["authorization_code".to_string()],
            token_endpoint_auth_method: "none".to_string(),
            response_types: vec!["code".to_string()],
            scope: None,
            application_type: None,
        };
        let json = serde_json::to_value(&req).unwrap();
        assert!(!json.as_object().unwrap().contains_key("application_type"));
    }

    // -- OAuthClientConfig application_type (SEP-837) --

    #[test]
    fn oauth_client_config_defaults_application_type_to_native() {
        let config = super::OAuthClientConfig::new("client-id", "http://127.0.0.1:8080/callback");
        assert_eq!(config.application_type.as_deref(), Some("native"));
    }

    #[test]
    fn oauth_client_config_with_application_type_overrides_default() {
        let config = super::OAuthClientConfig::new("client-id", "https://app.example.com/callback")
            .with_application_type("web");
        assert_eq!(config.application_type.as_deref(), Some("web"));
    }

    // -- client credentials (SEP-1046) --

    #[cfg(feature = "auth-client-credentials-jwt")]
    #[test]
    fn client_authentication_audience_defaults_to_metadata_issuer() {
        let metadata = AuthorizationMetadata {
            authorization_endpoint: "https://auth.example.com/authorize".to_string(),
            token_endpoint: "https://auth.example.com/token".to_string(),
            issuer: Some("https://auth.example.com".to_string()),
            ..Default::default()
        };

        let audience = super::client_authentication_audience(&metadata, None).unwrap();

        assert_eq!(audience, "https://auth.example.com");
    }

    #[cfg(feature = "auth-client-credentials-jwt")]
    #[test]
    fn client_authentication_audience_honors_explicit_override() {
        let metadata = AuthorizationMetadata {
            authorization_endpoint: "https://auth.example.com/authorize".to_string(),
            token_endpoint: "https://auth.example.com/token".to_string(),
            issuer: Some("https://auth.example.com".to_string()),
            ..Default::default()
        };

        let audience = super::client_authentication_audience(
            &metadata,
            Some("https://legacy.example.com/token"),
        )
        .unwrap();

        assert_eq!(audience, "https://legacy.example.com/token");
    }

    #[cfg(feature = "auth-client-credentials-jwt")]
    #[test]
    fn client_authentication_audience_rejects_missing_metadata_issuer() {
        let metadata = AuthorizationMetadata {
            authorization_endpoint: "https://auth.example.com/authorize".to_string(),
            token_endpoint: "https://auth.example.com/token".to_string(),
            ..Default::default()
        };

        let error = super::client_authentication_audience(&metadata, None).unwrap_err();

        assert!(matches!(error, AuthError::ClientCredentialsError(_)));
    }

    #[cfg(feature = "auth-client-credentials-jwt")]
    #[test]
    fn client_authentication_header_sets_explicit_type() {
        let header = super::client_authentication_header(super::JwtSigningAlgorithm::ES256);

        assert_eq!(header.typ.as_deref(), Some("client-authentication+jwt"));
    }

    #[cfg(feature = "auth-client-credentials-jwt")]
    #[test]
    fn client_credentials_endpoint_allows_http_between_loopback_hosts() {
        let resource = Url::parse("http://localhost:8000/mcp").unwrap();
        let token_endpoint = Url::parse("http://127.0.0.1:9000/token").unwrap();

        assert!(super::is_allowed_client_credentials_endpoint(
            &resource,
            &token_endpoint
        ));
    }

    #[cfg(feature = "auth-client-credentials-jwt")]
    #[test]
    fn client_credentials_endpoint_rejects_http_to_non_loopback_host() {
        let resource = Url::parse("http://localhost:8000/mcp").unwrap();
        let token_endpoint = Url::parse("http://auth.example.com/token").unwrap();

        assert!(!super::is_allowed_client_credentials_endpoint(
            &resource,
            &token_endpoint
        ));
    }

    #[tokio::test]
    async fn configure_client_credentials_uses_request_body_auth_for_client_secret() {
        let mut mgr = manager_with_metadata(None).await;
        let config = super::ClientCredentialsConfig::ClientSecret {
            client_id: "my-m2m-client".to_string(),
            client_secret: "super-secret".to_string(),
            scopes: vec!["read".to_string()],
            resource: None,
        };
        mgr.configure_client_credentials(&config).unwrap();
        let oauth_client = mgr.oauth_client.as_ref().unwrap();
        assert!(matches!(oauth_client.auth_type(), AuthType::RequestBody));
    }

    #[test]
    fn oauth_client_config_debug_redacts_client_secret() {
        let config = OAuthClientConfig::new("client-id", "http://localhost:8080/callback")
            .with_client_secret("client-secret-value");

        let rendered = format!("{config:?}");

        assert!(!rendered.contains("client-secret-value"), "{rendered}");
        assert!(rendered.contains("client-id"), "{rendered}");
    }

    #[test]
    fn client_registration_response_debug_redacts_client_secret() {
        let mut response = ClientRegistrationResponse::new("client-id", vec![]);
        response.client_secret = Some("client-secret-value".to_string());

        let rendered = format!("{response:?}");

        assert!(!rendered.contains("client-secret-value"), "{rendered}");
        assert!(rendered.contains("client-id"), "{rendered}");
    }

    #[test]
    fn client_registration_response_debug_prints_additional_field_names_only() {
        let mut response = ClientRegistrationResponse::new("client-id", vec![]);
        response.additional_fields.insert(
            "registration_access_token".to_string(),
            serde_json::json!("registration-token-value"),
        );

        let rendered = format!("{response:?}");

        assert!(!rendered.contains("registration-token-value"), "{rendered}");
        assert!(rendered.contains("registration_access_token"), "{rendered}");
    }

    #[test]
    fn client_secret_credentials_debug_redacts_secret() {
        let config = super::ClientCredentialsConfig::ClientSecret {
            client_id: "client-id".to_string(),
            client_secret: "client-secret-value".to_string(),
            scopes: vec![],
            resource: None,
        };

        let rendered = format!("{config:?}");

        assert!(!rendered.contains("client-secret-value"), "{rendered}");
    }

    #[cfg(feature = "auth-client-credentials-jwt")]
    #[test]
    fn private_key_jwt_credentials_debug_redacts_signing_key() {
        let config = super::ClientCredentialsConfig::PrivateKeyJwt {
            client_id: "client-id".to_string(),
            signing_key: b"private-signing-key-value".to_vec(),
            signing_algorithm: super::JwtSigningAlgorithm::RS256,
            token_endpoint_audience: None,
            scopes: vec![],
            resource: None,
        };

        let rendered = format!("{config:?}");

        assert!(
            !rendered.contains("private-signing-key-value"),
            "{rendered}"
        );
    }

    #[tokio::test]
    async fn configure_client_credentials_sets_correct_client_id() {
        let mut mgr = manager_with_metadata(None).await;
        let config = super::ClientCredentialsConfig::ClientSecret {
            client_id: "my-m2m-client".to_string(),
            client_secret: "super-secret".to_string(),
            scopes: vec!["read".to_string()],
            resource: None,
        };
        mgr.configure_client_credentials(&config).unwrap();
        let oauth_client = mgr.oauth_client.as_ref().unwrap();
        assert_eq!(oauth_client.client_id().as_str(), "my-m2m-client");
    }

    #[tokio::test]
    async fn configure_client_credentials_returns_error_without_metadata() {
        let mut mgr = AuthorizationManager::new("http://localhost").await.unwrap();
        let config = super::ClientCredentialsConfig::ClientSecret {
            client_id: "id".to_string(),
            client_secret: "secret".to_string(),
            scopes: vec![],
            resource: None,
        };
        let err = mgr.configure_client_credentials(&config).unwrap_err();
        assert!(matches!(err, AuthError::NoAuthorizationSupport));
    }

    #[tokio::test]
    async fn validate_client_credentials_metadata_rejects_unsupported_method() {
        let mut additional_fields = HashMap::new();
        additional_fields.insert(
            "token_endpoint_auth_methods_supported".to_string(),
            // Neither client_secret_post nor client_secret_basic — should be rejected.
            serde_json::json!(["tls_client_auth", "private_key_jwt"]),
        );
        let meta = AuthorizationMetadata {
            authorization_endpoint: "http://localhost/authorize".to_string(),
            token_endpoint: "http://localhost/token".to_string(),
            additional_fields,
            ..Default::default()
        };
        let mgr = manager_with_metadata(Some(meta)).await;
        let config = super::ClientCredentialsConfig::ClientSecret {
            client_id: "id".to_string(),
            client_secret: "secret".to_string(),
            scopes: vec![],
            resource: None,
        };
        let err = mgr
            .validate_client_credentials_metadata(&config)
            .unwrap_err();
        assert!(
            err.to_string().contains("tls_client_auth"),
            "expected error to mention unsupported method, got: {err}"
        );
    }

    fn client_secret_credentials_config() -> super::ClientCredentialsConfig {
        super::ClientCredentialsConfig::ClientSecret {
            client_id: "id".to_string(),
            client_secret: "secret".to_string(),
            scopes: vec![],
            resource: None,
        }
    }

    fn metadata_with_auth_methods(methods: serde_json::Value) -> AuthorizationMetadata {
        let mut additional_fields = HashMap::new();
        additional_fields.insert("token_endpoint_auth_methods_supported".to_string(), methods);
        AuthorizationMetadata {
            authorization_endpoint: "http://localhost/authorize".to_string(),
            token_endpoint: "http://localhost/token".to_string(),
            additional_fields,
            ..Default::default()
        }
    }

    #[rstest]
    #[case::supported_methods(Some(serde_json::json!([
        "client_secret_post",
        "client_secret_basic"
    ])))]
    #[case::field_absent(None)]
    #[case::client_secret_basic_only(Some(serde_json::json!(["client_secret_basic"])))]
    #[tokio::test]
    async fn validate_client_credentials_metadata_accepts_supported_configurations(
        #[case] auth_methods: Option<serde_json::Value>,
    ) {
        let mgr = manager_with_metadata(auth_methods.map(metadata_with_auth_methods)).await;
        let config = client_secret_credentials_config();

        mgr.validate_client_credentials_metadata(&config).unwrap();
    }

    #[tokio::test]
    async fn configure_client_credentials_uses_basic_auth_when_server_only_supports_basic() {
        let mut additional_fields = HashMap::new();
        additional_fields.insert(
            "token_endpoint_auth_methods_supported".to_string(),
            serde_json::json!(["client_secret_basic"]),
        );
        let meta = AuthorizationMetadata {
            authorization_endpoint: "http://localhost/authorize".to_string(),
            token_endpoint: "http://localhost/token".to_string(),
            additional_fields,
            ..Default::default()
        };
        let mut mgr = manager_with_metadata(Some(meta)).await;
        let config = super::ClientCredentialsConfig::ClientSecret {
            client_id: "id".to_string(),
            client_secret: "secret".to_string(),
            scopes: vec![],
            resource: None,
        };
        mgr.configure_client_credentials(&config).unwrap();
        let oauth_client = mgr.oauth_client.as_ref().unwrap();
        assert!(
            !matches!(oauth_client.auth_type(), AuthType::RequestBody),
            "expected HTTP Basic auth when server only supports client_secret_basic"
        );
    }

    #[tokio::test]
    async fn client_credentials_exchange_records_the_token_endpoint_when_metadata_has_no_issuer() {
        let client = RecordingOAuthHttpClient::with_responses(vec![http_response(
            200,
            serde_json::json!({
                "access_token": "m2m-token",
                "token_type": "Bearer",
                "expires_in": 3600
            }),
        )]);
        let mut manager = AuthorizationManager::new_with_oauth_http_client(
            "https://mcp.example.com/mcp",
            Arc::new(client),
        )
        .await
        .unwrap();
        manager.set_metadata(auth_server_metadata(None));
        let config = super::ClientCredentialsConfig::ClientSecret {
            client_id: "m2m-client".to_string(),
            client_secret: "test-secret".to_string(),
            scopes: vec![],
            resource: Some("https://mcp.example.com/mcp".to_string()),
        };
        manager.configure_client_credentials(&config).unwrap();

        manager.exchange_client_credentials(&config).await.unwrap();

        let saved = manager.credential_store.load().await.unwrap().unwrap();
        assert_eq!(
            saved.issuer.as_deref(),
            Some("https://auth.example.com/token")
        );
    }

    #[tokio::test]
    async fn oauth_state_restores_manager_after_failed_client_credentials() {
        let client = Arc::new(RecordingOAuthHttpClient::default());
        let mut state = super::OAuthState::new_with_oauth_http_client(
            "https://mcp.example.com/mcp",
            client.clone(),
        )
        .await
        .unwrap();
        let config = super::ClientCredentialsConfig::ClientSecret {
            client_id: "m2m-client".to_string(),
            client_secret: "test-secret".to_string(),
            scopes: vec![],
            resource: Some("https://mcp.example.com/mcp".to_string()),
        };

        assert!(
            state
                .authenticate_client_credentials(config.clone())
                .await
                .is_err()
        );
        assert!(
            matches!(state, super::OAuthState::Unauthorized(_)),
            "state should remain Unauthorized after a failed client credentials attempt"
        );

        let after_first_failure = client.requests().len();
        let mut retry_responses = preregistered_discovery_responses();
        retry_responses.push(http_response(
            200,
            serde_json::json!({
                "access_token": "m2m-token",
                "token_type": "Bearer",
                "expires_in": 3600
            }),
        ));
        client.responses.lock().unwrap().extend(retry_responses);

        state.authenticate_client_credentials(config).await.unwrap();
        assert!(matches!(state, super::OAuthState::Authorized(_)));

        let retry: Vec<String> = client.requests()[after_first_failure..]
            .iter()
            .map(|r| r.uri.clone())
            .collect();
        assert!(
            retry
                .first()
                .is_some_and(|uri| uri.starts_with("https://mcp.example.com")),
            "retry must start at the original server, got {retry:?}"
        );
        assert!(
            !retry.iter().any(|uri| uri.starts_with("http://localhost")),
            "retry must not fall back to localhost placeholder, got {retry:?}"
        );
        let (_, creds) = state.get_credentials().await.unwrap();
        assert_eq!(creds.unwrap().access_token().secret(), "m2m-token");
    }

    #[tokio::test]
    async fn oauth_state_restores_manager_after_failed_set_credentials() {
        use oauth2::Scope;

        let client = Arc::new(RecordingOAuthHttpClient::default());
        let mut state = super::OAuthState::new_with_oauth_http_client(
            "https://mcp.example.com/mcp",
            client.clone(),
        )
        .await
        .unwrap();

        let mut token = make_token_response("saved-token", Some(3600));
        token.set_scopes(Some(vec![Scope::new("read".to_string())]));

        assert!(state.set_credentials("id", token.clone()).await.is_err());
        match &state {
            super::OAuthState::Unauthorized(manager) => {
                assert!(
                    manager.current_scopes.read().await.is_empty(),
                    "failed set_credentials must not mutate current_scopes"
                );
            }
            _ => panic!("state should remain Unauthorized after failed set_credentials"),
        }

        let after_first_failure = client.requests().len();
        client
            .responses
            .lock()
            .unwrap()
            .extend(preregistered_discovery_responses());

        state.set_credentials("id", token).await.unwrap();
        assert!(matches!(state, super::OAuthState::Authorized(_)));

        let retry: Vec<String> = client.requests()[after_first_failure..]
            .iter()
            .map(|r| r.uri.clone())
            .collect();
        assert!(
            retry
                .first()
                .is_some_and(|uri| uri.starts_with("https://mcp.example.com")),
            "retry must start at the original server, got {retry:?}"
        );
        assert!(
            !retry.iter().any(|uri| uri.starts_with("http://localhost")),
            "retry must not fall back to localhost placeholder, got {retry:?}"
        );
        let (client_id, creds) = state.get_credentials().await.unwrap();
        assert_eq!(client_id, "id");
        assert_eq!(creds.unwrap().access_token().secret(), "saved-token");
    }

    #[tokio::test]
    async fn oauth_state_preserves_state_on_wrong_state_transitions() {
        let client = Arc::new(RecordingOAuthHttpClient::with_responses(
            preregistered_discovery_responses(),
        ));
        let mut state = super::OAuthState::new_with_oauth_http_client(
            "https://mcp.example.com/mcp",
            client.clone(),
        )
        .await
        .unwrap();

        assert!(state.to_authorized_http_client().await.is_err());
        assert!(matches!(state, super::OAuthState::Unauthorized(_)));

        state
            .set_credentials("id", make_token_response("saved-token", Some(3600)))
            .await
            .unwrap();
        assert!(matches!(state, super::OAuthState::Authorized(_)));

        assert!(
            state
                .authenticate_client_credentials(client_secret_credentials_config())
                .await
                .is_err()
        );
        assert!(matches!(state, super::OAuthState::Authorized(_)));

        assert!(state.complete_authorization().await.is_err());
        assert!(matches!(state, super::OAuthState::Authorized(_)));

        let (client_id, creds) = state.get_credentials().await.unwrap();
        assert_eq!(client_id, "id");
        assert_eq!(creds.unwrap().access_token().secret(), "saved-token");
    }

    // -- expected authorization server issuer --

    /// Authorization server metadata as a caller would hand to `set_metadata`,
    /// with endpoints under `issuer` when there is one.
    fn metadata_with_issuer(issuer: Option<&str>) -> AuthorizationMetadata {
        let base = issuer
            .unwrap_or("https://auth.example.com")
            .trim_end_matches('/');
        AuthorizationMetadata {
            authorization_endpoint: format!("{base}/authorize"),
            token_endpoint: format!("{base}/token"),
            registration_endpoint: Some(format!("{base}/register")),
            issuer: issuer.map(str::to_string),
            ..Default::default()
        }
    }

    /// discovery responses for `https://mcp.example.com/`: a 401 without a
    /// metadata pointer, the protected resource metadata, then authorization
    /// server metadata that names `issuer` when there is one.
    fn root_discovery_responses(issuer: Option<&str>) -> Vec<HttpResponse> {
        let mut authorization_server_metadata = serde_json::json!({
            "authorization_endpoint": "https://auth.example.com/authorize",
            "token_endpoint": "https://auth.example.com/token"
        });
        if let Some(issuer) = issuer {
            authorization_server_metadata["issuer"] = serde_json::json!(issuer);
        }
        vec![
            empty_response(401),
            http_response(
                200,
                serde_json::json!({
                    "resource": "https://mcp.example.com/",
                    "authorization_servers": ["https://auth.example.com"]
                }),
            ),
            http_response(200, authorization_server_metadata),
        ]
    }

    /// An `OAuthState` for `https://mcp.example.com/mcp` that expects
    /// `expected_issuer`.
    async fn oauth_state_expecting_issuer(
        client: &RecordingOAuthHttpClient,
        expected_issuer: &str,
    ) -> super::OAuthState {
        let mut state = super::OAuthState::new_with_oauth_http_client(
            "https://mcp.example.com/mcp",
            Arc::new(client.clone()),
        )
        .await
        .unwrap();
        state.set_expected_issuer(expected_issuer).unwrap();
        state
    }

    fn m2m_credentials_config() -> super::ClientCredentialsConfig {
        super::ClientCredentialsConfig::ClientSecret {
            client_id: "m2m-client".to_string(),
            client_secret: "test-secret".to_string(),
            scopes: vec![],
            resource: Some("https://mcp.example.com/mcp".to_string()),
        }
    }

    #[rstest]
    #[case::exact_match(
        Some("https://auth.example.com"),
        Some("https://auth.example.com"),
        "accepted"
    )]
    #[case::root_trailing_slash(
        Some("https://auth.example.com"),
        Some("https://auth.example.com/"),
        "accepted"
    )]
    #[case::other_host(
        Some("https://auth.example.com"),
        Some("https://login.example.com"),
        "mismatch"
    )]
    #[case::other_path(
        Some("https://auth.example.com/tenant1"),
        Some("https://auth.example.com/tenant2"),
        "mismatch"
    )]
    #[case::issuer_omitted(Some("https://auth.example.com"), None, "missing issuer")]
    #[case::no_expected_issuer(None, Some("https://login.example.com"), "accepted")]
    #[case::no_expected_issuer_and_issuer_omitted(None, None, "accepted")]
    #[tokio::test]
    async fn expected_issuer_accepts_matching_metadata_and_rejects_the_rest(
        #[case] expected_issuer: Option<&str>,
        #[case] metadata_issuer: Option<&str>,
        #[case] expected_outcome: &str,
    ) {
        let mut manager = AuthorizationManager::new("https://mcp.example.com/mcp")
            .await
            .unwrap();
        if let Some(expected_issuer) = expected_issuer {
            manager.set_expected_issuer(expected_issuer).unwrap();
        }

        let outcome = match manager.check_expected_issuer(&metadata_with_issuer(metadata_issuer)) {
            Ok(()) => "accepted",
            Err(AuthError::AuthorizationServerMismatch { .. }) => "mismatch",
            Err(AuthError::AuthorizationServerMissingIssuer { .. }) => "missing issuer",
            Err(_) => "another error",
        };

        assert_eq!(outcome, expected_outcome);
    }

    #[rstest]
    #[case::another_issuer(
        root_discovery_responses(Some("https://auth.example.com")),
        false,
        "Authorization server issuer mismatch: expected https://login.example.com, received https://auth.example.com"
    )]
    #[case::no_metadata_published(
        vec![
            empty_response(404),
            empty_response(404),
            empty_response(404),
            empty_response(404),
        ],
        false,
        "Authorization server response missing required issuer: expected https://login.example.com"
    )]
    #[case::issuer_omitted(
        root_discovery_responses(None),
        true,
        "Authorization server response missing required issuer: expected https://login.example.com"
    )]
    #[tokio::test]
    async fn resolve_metadata_reports_an_issuer_other_than_the_expected_one(
        #[case] responses: Vec<HttpResponse>,
        #[case] allow_missing_issuer: bool,
        #[case] expected_error: &str,
    ) {
        let client = RecordingOAuthHttpClient::with_responses(responses);
        let mut manager = AuthorizationManager::new_with_oauth_http_client(
            "https://mcp.example.com/",
            Arc::new(client),
        )
        .await
        .unwrap();
        manager.set_allow_missing_issuer(allow_missing_issuer);
        manager
            .set_expected_issuer("https://login.example.com")
            .unwrap();

        let error = manager.resolve_metadata().await.unwrap_err();

        assert_eq!(error.to_string(), expected_error);
    }

    #[tokio::test]
    async fn expected_issuer_is_compared_with_the_first_listed_server_that_publishes_metadata() {
        let client = RecordingOAuthHttpClient::with_responses(vec![
            empty_response(401),
            http_response(
                200,
                serde_json::json!({
                    "resource": "https://mcp.example.com/",
                    "authorization_servers": [
                        "https://auth.example.com",
                        "https://login.example.com"
                    ]
                }),
            ),
            http_response(
                200,
                serde_json::json!({
                    "issuer": "https://auth.example.com",
                    "authorization_endpoint": "https://auth.example.com/authorize",
                    "token_endpoint": "https://auth.example.com/token"
                }),
            ),
        ]);
        let mut manager = AuthorizationManager::new_with_oauth_http_client(
            "https://mcp.example.com/",
            Arc::new(client.clone()),
        )
        .await
        .unwrap();
        manager
            .set_expected_issuer("https://login.example.com")
            .unwrap();

        let error = manager.resolve_metadata().await.unwrap_err();

        assert!(
            matches!(
                &error,
                AuthError::AuthorizationServerMismatch { received_issuer, .. }
                    if received_issuer == "https://auth.example.com"
            ),
            "got {error:?}"
        );
        assert!(
            client
                .requests()
                .iter()
                .all(|request| !request.uri.contains("login.example.com")),
            "requested {:?}",
            client
                .requests()
                .iter()
                .map(|request| &request.uri)
                .collect::<Vec<_>>()
        );
    }

    #[tokio::test]
    async fn resolved_metadata_from_the_expected_issuer_configures_a_client() {
        let client = RecordingOAuthHttpClient::with_responses(root_discovery_responses(Some(
            "https://auth.example.com",
        )));
        let mut manager = AuthorizationManager::new_with_oauth_http_client(
            "https://mcp.example.com/",
            Arc::new(client),
        )
        .await
        .unwrap();
        manager
            .set_expected_issuer("https://auth.example.com")
            .unwrap();

        let resolution = manager.resolve_metadata().await.unwrap();
        manager.set_metadata(resolution.metadata);
        manager.configure_client(test_client_config()).unwrap();

        let (client_id, _) = manager.get_credentials().await.unwrap();
        assert_eq!(client_id, "my-client");
    }

    #[tokio::test]
    async fn client_credentials_completes_when_the_discovered_issuer_is_expected() {
        let mut responses = preregistered_discovery_responses();
        responses.push(http_response(
            200,
            serde_json::json!({
                "access_token": "m2m-token",
                "token_type": "Bearer",
                "expires_in": 3600
            }),
        ));
        let client = RecordingOAuthHttpClient::with_responses(responses);
        let mut state = oauth_state_expecting_issuer(&client, "https://auth.example.com").await;

        state
            .authenticate_client_credentials(m2m_credentials_config())
            .await
            .unwrap();

        assert!(matches!(state, super::OAuthState::Authorized(_)));
        let (_, creds) = state.get_credentials().await.unwrap();
        assert_eq!(creds.unwrap().access_token().secret(), "m2m-token");
    }

    #[tokio::test]
    async fn client_credentials_stays_unauthorized_when_the_discovered_issuer_is_not_expected() {
        let client = RecordingOAuthHttpClient::with_responses(preregistered_discovery_responses());
        let mut state = oauth_state_expecting_issuer(&client, "https://login.example.com").await;

        let error = state
            .authenticate_client_credentials(m2m_credentials_config())
            .await
            .unwrap_err();

        assert_eq!(
            error.to_string(),
            "Authorization server issuer mismatch: expected https://login.example.com, received https://auth.example.com"
        );
        assert!(
            matches!(state, super::OAuthState::Unauthorized(_)),
            "state should remain Unauthorized when the issuer is not the expected one"
        );
        assert_eq!(
            requested_uris(&client),
            [
                "https://mcp.example.com/mcp",
                "https://mcp.example.com/.well-known/oauth-protected-resource",
                "https://auth.example.com/.well-known/oauth-authorization-server",
            ]
        );
    }

    #[tokio::test]
    async fn set_credentials_stores_nothing_when_the_discovered_issuer_is_not_expected() {
        let client = RecordingOAuthHttpClient::with_responses(published_metadata_responses());
        let mut state = oauth_state_expecting_issuer(&client, "https://login.example.com").await;

        let error = state
            .set_credentials(
                "saved-client",
                make_token_response("saved-token", Some(3600)),
            )
            .await
            .unwrap_err();

        assert_eq!(
            error.to_string(),
            "Authorization server issuer mismatch: expected https://login.example.com, received https://auth.example.com"
        );
        let super::OAuthState::Unauthorized(manager) = &state else {
            panic!("state should remain Unauthorized when the issuer is not the expected one");
        };
        assert!(
            manager.credential_store.load().await.unwrap().is_none(),
            "set_credentials must not store credentials for an issuer it did not expect"
        );
    }

    struct UnansweredOAuthHttpClient;

    impl OAuthHttpClient for UnansweredOAuthHttpClient {
        fn execute(&self, _request: OAuthHttpRequest) -> OAuthHttpClientFuture<'_> {
            Box::pin(std::future::pending())
        }
    }

    struct UnfinishedSaveStateStore;

    #[async_trait::async_trait]
    impl StateStore for UnfinishedSaveStateStore {
        async fn save(
            &self,
            _csrf_token: &str,
            _state: StoredAuthorizationState,
        ) -> Result<(), AuthError> {
            std::future::pending().await
        }

        async fn load(
            &self,
            _csrf_token: &str,
        ) -> Result<Option<StoredAuthorizationState>, AuthError> {
            Ok(None)
        }

        async fn delete(&self, _csrf_token: &str) -> Result<(), AuthError> {
            Ok(())
        }
    }

    fn preregistered_request() -> AuthorizationRequest {
        AuthorizationRequest::new("http://localhost:8080/callback")
            .with_preregistered_client("preregistered-client")
            .with_client_secret("secret")
    }

    fn assert_unauthorized_for_the_original_server(state: &super::OAuthState) {
        let super::OAuthState::Unauthorized(manager) = state else {
            panic!("state should remain Unauthorized");
        };
        assert_eq!(manager.base_url.as_str(), "https://mcp.example.com/mcp");
        assert_eq!(
            manager.expected_issuer.as_deref(),
            Some("https://auth.example.com")
        );
    }

    #[tokio::test]
    async fn cancelled_start_authorization_during_discovery_keeps_the_state() {
        let mut state = super::OAuthState::new_with_oauth_http_client(
            "https://mcp.example.com/mcp",
            Arc::new(UnansweredOAuthHttpClient),
        )
        .await
        .unwrap();
        state
            .set_expected_issuer("https://auth.example.com")
            .unwrap();

        let cancelled = tokio::time::timeout(
            std::time::Duration::from_millis(20),
            state.start_authorization(preregistered_request()),
        )
        .await;

        assert!(cancelled.is_err(), "got {cancelled:?}");
        assert_unauthorized_for_the_original_server(&state);
    }

    #[tokio::test]
    async fn cancelled_start_authorization_while_saving_its_state_keeps_the_state() {
        let mut responses = preregistered_discovery_responses();
        responses.extend(preregistered_discovery_responses());
        let client = RecordingOAuthHttpClient::with_responses(responses);
        let mut state = oauth_state_expecting_issuer(&client, "https://auth.example.com").await;
        let super::OAuthState::Unauthorized(manager) = &mut state else {
            unreachable!();
        };
        manager.set_state_store(UnfinishedSaveStateStore);

        let cancelled = tokio::time::timeout(
            std::time::Duration::from_millis(20),
            state.start_authorization(preregistered_request()),
        )
        .await;

        assert!(cancelled.is_err(), "got {cancelled:?}");
        assert_unauthorized_for_the_original_server(&state);
        let super::OAuthState::Unauthorized(manager) = &mut state else {
            unreachable!();
        };
        manager.set_state_store(InMemoryStateStore::default());
        state
            .start_authorization(preregistered_request())
            .await
            .unwrap();
        assert!(
            requested_uris(&client)
                .iter()
                .all(|uri| !uri.starts_with("http://localhost")),
            "requested {:?}",
            requested_uris(&client)
        );
    }

    #[tokio::test]
    async fn cancelled_request_scope_upgrade_keeps_the_authorized_state() {
        let client = RecordingOAuthHttpClient::with_responses(published_metadata_responses());
        let mut state = super::OAuthState::new_with_oauth_http_client(
            "https://mcp.example.com/mcp",
            Arc::new(client),
        )
        .await
        .unwrap();
        state
            .set_credentials(
                "saved-client",
                make_token_response("saved-token", Some(3600)),
            )
            .await
            .unwrap();
        let super::OAuthState::Authorized(manager) = &mut state else {
            panic!("set_credentials should authorize");
        };
        manager.set_state_store(UnfinishedSaveStateStore);

        let cancelled = tokio::time::timeout(
            std::time::Duration::from_millis(20),
            state.request_scope_upgrade("admin", "http://localhost:8080/callback"),
        )
        .await;

        assert!(cancelled.is_err(), "got {cancelled:?}");
        let super::OAuthState::Authorized(manager) = &state else {
            panic!("state should remain Authorized");
        };
        assert_eq!(manager.base_url.as_str(), "https://mcp.example.com/mcp");
        assert_eq!(manager.get_access_token().await.unwrap(), "saved-token");
    }

    #[tokio::test]
    async fn start_authorization_opens_a_session_when_the_discovered_issuer_is_expected() {
        let client = RecordingOAuthHttpClient::with_responses(preregistered_discovery_responses());
        let mut state = oauth_state_expecting_issuer(&client, "https://auth.example.com").await;

        let request = AuthorizationRequest::new("http://localhost:8080/callback")
            .with_preregistered_client("preregistered-client")
            .with_client_secret("secret");
        state.start_authorization(request).await.unwrap();

        assert!(matches!(state, super::OAuthState::Session(_)));
    }

    #[rstest]
    #[case::preregistered_client(
        AuthorizationRequest::new("http://localhost:8080/callback")
            .with_preregistered_client("preregistered-client")
            .with_client_secret("secret")
    )]
    #[case::client_metadata_url(
        AuthorizationRequest::new("http://localhost:8080/callback")
            .with_client_metadata_url("https://client.example.com/metadata.json")
    )]
    #[case::dynamic_registration(
        AuthorizationRequest::new("http://localhost:8080/callback").with_client_name("My MCP Client")
    )]
    #[tokio::test]
    async fn start_authorization_returns_to_unauthorized_when_the_discovered_issuer_is_not_expected(
        #[case] request: AuthorizationRequest,
    ) {
        let client = RecordingOAuthHttpClient::with_responses(preregistered_discovery_responses());
        let mut state = oauth_state_expecting_issuer(&client, "https://login.example.com").await;

        let error = state.start_authorization(request).await.unwrap_err();

        assert_eq!(
            error.to_string(),
            "Authorization server issuer mismatch: expected https://login.example.com, received https://auth.example.com"
        );
        assert!(
            matches!(state, super::OAuthState::Unauthorized(_)),
            "state should return to Unauthorized when the issuer is not the expected one"
        );
        assert_eq!(
            requested_uris(&client),
            [
                "https://mcp.example.com/mcp",
                "https://mcp.example.com/.well-known/oauth-protected-resource",
                "https://auth.example.com/.well-known/oauth-authorization-server",
            ]
        );
    }

    #[tokio::test]
    async fn initialize_from_store_keeps_stored_credentials_when_the_discovered_issuer_is_not_expected()
     {
        let client = RecordingOAuthHttpClient::with_responses(published_metadata_responses());
        let store = InMemoryCredentialStore::new();
        store
            .save(
                StoredCredentials::new(
                    "saved-client".to_string(),
                    Some(make_token_response("saved-token", Some(3600))),
                    vec![],
                    Some(AuthorizationManager::now_epoch_secs()),
                )
                .with_issuer(Some("https://login.example.com".to_string())),
            )
            .await
            .unwrap();
        let mut manager = AuthorizationManager::new_with_oauth_http_client(
            "https://mcp.example.com/mcp",
            Arc::new(client),
        )
        .await
        .unwrap();
        manager
            .set_expected_issuer("https://login.example.com")
            .unwrap();
        manager.set_credential_store(store.clone());

        let error = manager.initialize_from_store().await.unwrap_err();
        let stored = store.load().await.unwrap().unwrap();

        assert_eq!(
            error.to_string(),
            "Authorization server issuer mismatch: expected https://login.example.com, received https://auth.example.com"
        );
        assert_eq!(
            (stored.client_id.as_str(), stored.token_response.is_some()),
            ("saved-client", true)
        );
    }

    #[rstest]
    #[case::registered_client("saved-client")]
    #[case::cimd_client("https://client.example.com/metadata.json")]
    #[tokio::test]
    async fn initialize_from_store_keeps_stored_credentials_when_the_set_metadata_issuer_is_not_expected(
        #[case] client_id: &str,
    ) {
        let client = RecordingOAuthHttpClient::default();
        let store = InMemoryCredentialStore::new();
        store
            .save(
                StoredCredentials::new(
                    client_id.to_string(),
                    Some(make_token_response("saved-token", Some(3600))),
                    vec![],
                    Some(AuthorizationManager::now_epoch_secs()),
                )
                .with_issuer(Some("https://auth.example.com".to_string())),
            )
            .await
            .unwrap();
        let mut manager = AuthorizationManager::new_with_oauth_http_client(
            "https://mcp.example.com/mcp",
            Arc::new(client.clone()),
        )
        .await
        .unwrap();
        manager
            .set_expected_issuer("https://auth.example.com")
            .unwrap();
        manager.set_credential_store(store.clone());
        manager.set_metadata(metadata_with_issuer(Some("https://other.example.com")));

        let error = manager.initialize_from_store().await.unwrap_err();
        let stored = store.load().await.unwrap().unwrap();

        assert_eq!(
            error.to_string(),
            "Authorization server issuer mismatch: expected https://auth.example.com, received https://other.example.com"
        );
        assert_eq!(
            (
                stored.client_id.as_str(),
                stored.token_response.is_some(),
                stored.issuer.as_deref()
            ),
            (client_id, true, Some("https://auth.example.com"))
        );
        assert!(manager.oauth_client.is_none());
        assert!(client.requests().is_empty());
    }

    #[derive(Debug, Clone, Copy)]
    enum ConfigureCall {
        Client,
        ClientId,
        ClientCredentials,
        RegisterClient,
    }

    #[rstest]
    #[case::configure_client(ConfigureCall::Client)]
    #[case::configure_client_id(ConfigureCall::ClientId)]
    #[case::configure_client_credentials(ConfigureCall::ClientCredentials)]
    #[case::register_client(ConfigureCall::RegisterClient)]
    #[tokio::test]
    async fn configure_client_rejects_metadata_from_another_issuer(#[case] call: ConfigureCall) {
        let client = RecordingOAuthHttpClient::default();
        let mut manager = AuthorizationManager::new_with_oauth_http_client(
            "https://mcp.example.com/mcp",
            Arc::new(client.clone()),
        )
        .await
        .unwrap();
        manager
            .set_expected_issuer("https://auth.example.com")
            .unwrap();
        manager.set_metadata(metadata_with_issuer(Some("https://other.example.com")));

        let error = match call {
            ConfigureCall::Client => manager.configure_client(test_client_config()),
            ConfigureCall::ClientId => manager.configure_client_id("my-client"),
            ConfigureCall::ClientCredentials => {
                manager.configure_client_credentials(&m2m_credentials_config())
            }
            ConfigureCall::RegisterClient => manager
                .register_client("My MCP Client", "http://localhost:8080/callback", &[])
                .await
                .map(|_| ()),
        }
        .unwrap_err();

        assert_eq!(
            error.to_string(),
            "Authorization server issuer mismatch: expected https://auth.example.com, received https://other.example.com"
        );
        assert!(
            manager.oauth_client.is_none(),
            "no OAuth client must be configured from metadata of another issuer"
        );
        assert!(
            client.requests().is_empty(),
            "metadata of another issuer must be rejected before any request"
        );
    }

    #[cfg(feature = "auth-client-credentials-jwt")]
    #[tokio::test]
    async fn private_key_jwt_exchange_rejects_metadata_from_another_issuer() {
        let mut manager = AuthorizationManager::new_with_oauth_http_client(
            "https://mcp.example.com/mcp",
            Arc::new(RecordingOAuthHttpClient::default()),
        )
        .await
        .unwrap();
        manager
            .set_expected_issuer("https://auth.example.com")
            .unwrap();
        manager.set_metadata(metadata_with_issuer(Some("https://other.example.com")));
        let config = super::ClientCredentialsConfig::PrivateKeyJwt {
            client_id: "m2m-client".to_string(),
            signing_key: b"signing-key".to_vec(),
            signing_algorithm: super::JwtSigningAlgorithm::RS256,
            token_endpoint_audience: None,
            scopes: vec![],
            resource: Some("https://mcp.example.com/mcp".to_string()),
        };

        let error = manager
            .exchange_client_credentials(&config)
            .await
            .unwrap_err();

        assert_eq!(
            error.to_string(),
            "Authorization server issuer mismatch: expected https://auth.example.com, received https://other.example.com"
        );
    }

    #[tokio::test]
    async fn set_expected_issuer_is_refused_once_metadata_is_set() {
        let mut manager = manager_with_metadata(None).await;

        let error = manager
            .set_expected_issuer("https://auth.example.com")
            .unwrap_err();

        assert!(
            matches!(error, AuthError::InternalError(_)),
            "expected the setter to be refused, got: {error:?}"
        );
        // the refused value is not kept, so the metadata set earlier still works
        manager.configure_client(test_client_config()).unwrap();
    }

    #[tokio::test]
    async fn set_expected_issuer_is_refused_outside_the_unauthorized_state() {
        let mut authorized = super::OAuthState::new_with_oauth_http_client(
            "https://mcp.example.com/mcp",
            Arc::new(RecordingOAuthHttpClient::with_responses(
                published_metadata_responses(),
            )),
        )
        .await
        .unwrap();
        authorized
            .set_credentials(
                "saved-client",
                make_token_response("saved-token", Some(3600)),
            )
            .await
            .unwrap();
        let mut session = super::OAuthState::new_with_oauth_http_client(
            "https://mcp.example.com/mcp",
            Arc::new(RecordingOAuthHttpClient::with_responses(
                preregistered_discovery_responses(),
            )),
        )
        .await
        .unwrap();
        session
            .start_authorization(
                AuthorizationRequest::new("http://localhost:8080/callback")
                    .with_preregistered_client("preregistered-client"),
            )
            .await
            .unwrap();

        let authorized_error = authorized
            .set_expected_issuer("https://auth.example.com")
            .unwrap_err();
        let session_error = session
            .set_expected_issuer("https://auth.example.com")
            .unwrap_err();

        assert!(
            matches!(authorized_error, AuthError::InternalError(_)),
            "expected the setter to be refused once authorized, got: {authorized_error:?}"
        );
        assert!(
            matches!(session_error, AuthError::InternalError(_)),
            "expected the setter to be refused during a session, got: {session_error:?}"
        );
        assert!(matches!(authorized, super::OAuthState::Authorized(_)));
        assert!(matches!(session, super::OAuthState::Session(_)));
    }

    #[test]
    fn client_credentials_config_returns_correct_accessor_values() {
        let config = super::ClientCredentialsConfig::ClientSecret {
            client_id: "test-id".to_string(),
            client_secret: "test-secret".to_string(),
            scopes: vec!["scope1".to_string(), "scope2".to_string()],
            resource: Some("https://example.com".to_string()),
        };
        assert_eq!(config.client_id(), "test-id");
        assert_eq!(config.scopes(), &["scope1", "scope2"]);
        assert_eq!(config.resource(), Some("https://example.com"));
        assert_eq!(config.auth_method(), "client_secret_post");
    }

    #[test]
    fn extension_constant_matches_spec() {
        assert_eq!(
            super::EXTENSION_OAUTH_CLIENT_CREDENTIALS,
            "io.modelcontextprotocol/oauth-client-credentials"
        );
    }

    // -- refresh_token --

    fn make_token_response_with_refresh(
        access_token: &str,
        refresh_token: &str,
    ) -> OAuthTokenResponse {
        use oauth2::RefreshToken;
        let mut resp = make_token_response(access_token, Some(3600));
        resp.set_refresh_token(Some(RefreshToken::new(refresh_token.to_string())));
        resp
    }

    async fn manager_with_refresh_error(error: &'static str) -> AuthorizationManager {
        use axum::{Router, body::Body, http::Response, routing::post};

        let app = Router::new().route(
            "/token",
            post(move || async move {
                Response::builder()
                    .status(400)
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::json!({
                            "error": error,
                            "error_description": "refresh failed",
                        })
                        .to_string(),
                    ))
                    .unwrap()
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let mut manager = manager_with_metadata(Some(AuthorizationMetadata {
            authorization_endpoint: format!("http://{addr}/authorize"),
            token_endpoint: format!("http://{addr}/token"),
            ..Default::default()
        }))
        .await;
        manager.configure_client(test_client_config()).unwrap();
        manager
            .credential_store
            .save(StoredCredentials {
                client_id: "my-client".to_string(),
                token_response: Some(make_token_response_with_refresh(
                    "old-token",
                    "my-refresh-token",
                )),
                granted_scopes: vec![],
                token_received_at: Some(AuthorizationManager::now_epoch_secs()),
                issuer: Some(format!("http://{addr}/token")),
            })
            .await
            .unwrap();
        manager
    }

    #[tokio::test]
    async fn refresh_token_returns_error_when_no_stored_credentials() {
        let mut manager = manager_with_metadata(None).await;
        manager.configure_client(test_client_config()).unwrap();

        let err = manager.refresh_token().await.unwrap_err();
        assert!(
            matches!(err, AuthError::AuthorizationRequired),
            "expected AuthorizationRequired when no credentials stored, got: {err:?}"
        );
    }

    #[tokio::test]
    async fn refresh_token_returns_error_when_no_token_response() {
        let mut manager = manager_with_metadata(None).await;
        manager.configure_client(test_client_config()).unwrap();

        let stored = StoredCredentials {
            client_id: "my-client".to_string(),
            token_response: None,
            granted_scopes: vec![],
            token_received_at: None,
            issuer: None,
        };
        manager.credential_store.save(stored).await.unwrap();

        let err = manager.refresh_token().await.unwrap_err();
        assert!(
            matches!(err, AuthError::AuthorizationRequired),
            "expected AuthorizationRequired when token_response is None, got: {err:?}"
        );
    }

    #[tokio::test]
    async fn refresh_token_returns_error_when_no_refresh_token() {
        let mut manager = manager_with_metadata(None).await;
        manager.configure_client(test_client_config()).unwrap();

        let stored = StoredCredentials {
            client_id: "my-client".to_string(),
            token_response: Some(make_token_response("old-token", Some(3600))),
            granted_scopes: vec![],
            token_received_at: Some(AuthorizationManager::now_epoch_secs()),
            issuer: None,
        };
        manager.credential_store.save(stored).await.unwrap();

        let err = manager.refresh_token().await.unwrap_err();
        assert!(
            matches!(err, AuthError::AuthorizationRequired),
            "expected AuthorizationRequired when no refresh token, got: {err:?}"
        );
    }

    #[tokio::test]
    async fn invalid_grant_refresh_requires_reauthorization() {
        let manager = manager_with_refresh_error("invalid_grant").await;
        let before = manager.credential_store.load().await.unwrap();

        let err = manager.try_refresh_or_reauth().await.unwrap_err();

        assert!(
            matches!(err, AuthError::AuthorizationRequired),
            "expected AuthorizationRequired when the refresh token is rejected, got: {err:?}"
        );
        assert_eq!(
            serde_json::to_value(manager.credential_store.load().await.unwrap()).unwrap(),
            serde_json::to_value(before).unwrap(),
            "the default rejection callback must leave credentials unchanged"
        );
    }

    #[tokio::test]
    async fn temporary_refresh_failure_does_not_require_reauthorization() {
        let manager = manager_with_refresh_error("temporarily_unavailable").await;

        let err = manager.try_refresh_or_reauth().await.unwrap_err();

        assert!(
            matches!(err, AuthError::TokenRefreshFailed(_)),
            "expected TokenRefreshFailed for a temporary provider failure, got: {err:?}"
        );
    }

    #[tokio::test]
    async fn refresh_token_uses_client_configured_by_with_client() {
        use axum::{Router, body::Body, http::Response, routing::post};

        let received_header = Arc::new(std::sync::Mutex::new(None));
        let received_header_clone = Arc::clone(&received_header);
        let app = Router::new().route(
            "/token",
            post(move |headers: axum::http::HeaderMap| {
                let received_header = Arc::clone(&received_header_clone);
                async move {
                    *received_header.lock().unwrap() = headers
                        .get("x-custom-client")
                        .and_then(|value| value.to_str().ok())
                        .map(str::to_string);
                    Response::builder()
                        .status(200)
                        .header("content-type", "application/json")
                        .body(Body::from(
                            r#"{"access_token":"new-token","token_type":"Bearer","expires_in":3600}"#,
                        ))
                        .unwrap()
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let mut manager = manager_with_metadata(Some(AuthorizationMetadata {
            authorization_endpoint: format!("http://{addr}/authorize"),
            token_endpoint: format!("http://{addr}/token"),
            ..Default::default()
        }))
        .await;
        let mut default_headers = reqwest::header::HeaderMap::new();
        default_headers.insert("x-custom-client", "configured".parse().unwrap());
        manager
            .with_client(
                reqwest::Client::builder()
                    .default_headers(default_headers)
                    .build()
                    .unwrap(),
            )
            .unwrap();
        manager.configure_client(test_client_config()).unwrap();
        manager
            .credential_store
            .save(StoredCredentials {
                client_id: "my-client".to_string(),
                token_response: Some(make_token_response_with_refresh(
                    "old-token",
                    "my-refresh-token",
                )),
                granted_scopes: vec![],
                token_received_at: Some(AuthorizationManager::now_epoch_secs()),
                issuer: Some(format!("http://{addr}/token")),
            })
            .await
            .unwrap();

        manager.refresh_token().await.unwrap();

        assert_eq!(
            received_header.lock().unwrap().as_deref(),
            Some("configured")
        );
    }

    #[tokio::test]
    async fn exchange_code_uses_client_configured_by_with_client() {
        use axum::{Router, body::Body, http::Response, routing::post};

        let received_header = Arc::new(std::sync::Mutex::new(None));
        let received_header_clone = Arc::clone(&received_header);
        let app = Router::new().route(
            "/token",
            post(move |headers: axum::http::HeaderMap| {
                let received_header = Arc::clone(&received_header_clone);
                async move {
                    *received_header.lock().unwrap() = headers
                        .get("x-custom-client")
                        .and_then(|value| value.to_str().ok())
                        .map(str::to_string);
                    Response::builder()
                        .status(200)
                        .header("content-type", "application/json")
                        .body(Body::from(
                            r#"{"access_token":"new-token","token_type":"Bearer","expires_in":3600}"#,
                        ))
                        .unwrap()
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let mut manager = manager_with_metadata(Some(AuthorizationMetadata {
            authorization_endpoint: format!("http://{addr}/authorize"),
            token_endpoint: format!("http://{addr}/token"),
            ..Default::default()
        }))
        .await;
        let mut default_headers = reqwest::header::HeaderMap::new();
        default_headers.insert("x-custom-client", "configured".parse().unwrap());
        manager
            .with_client(
                reqwest::Client::builder()
                    .default_headers(default_headers)
                    .build()
                    .unwrap(),
            )
            .unwrap();
        manager.configure_client(test_client_config()).unwrap();
        let authorization_url = manager.get_authorization_url(&[]).await.unwrap();
        let state = Url::parse(&authorization_url)
            .unwrap()
            .query_pairs()
            .find(|(name, _)| name == "state")
            .unwrap()
            .1
            .into_owned();

        manager
            .exchange_code_for_token("authorization-code", &state)
            .await
            .unwrap();

        assert_eq!(
            received_header.lock().unwrap().as_deref(),
            Some("configured")
        );
    }

    #[tokio::test]
    async fn exchange_code_follows_redirects_with_with_client() {
        use std::sync::atomic::{AtomicBool, Ordering};

        use axum::{
            Router,
            body::Body,
            http::{Response, StatusCode},
            routing::post,
        };

        // The token endpoint replies with a 307 redirect; the with_client path reuses
        // the caller's redirect-following client, so the request is expected to follow
        // it to the final endpoint that returns the token.
        let final_endpoint_hit = Arc::new(AtomicBool::new(false));
        let final_endpoint_hit_clone = Arc::clone(&final_endpoint_hit);
        let app = Router::new()
            .route(
                "/token",
                post(|| async {
                    Response::builder()
                        .status(StatusCode::TEMPORARY_REDIRECT)
                        .header("location", "/token-final")
                        .body(Body::empty())
                        .unwrap()
                }),
            )
            .route(
                "/token-final",
                post(move || {
                    let final_endpoint_hit = Arc::clone(&final_endpoint_hit_clone);
                    async move {
                        final_endpoint_hit.store(true, Ordering::SeqCst);
                        Response::builder()
                            .status(200)
                            .header("content-type", "application/json")
                            .body(Body::from(
                                r#"{"access_token":"redirected-token","token_type":"Bearer","expires_in":3600}"#,
                            ))
                            .unwrap()
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let mut manager = manager_with_metadata(Some(AuthorizationMetadata {
            authorization_endpoint: format!("http://{addr}/authorize"),
            token_endpoint: format!("http://{addr}/token"),
            ..Default::default()
        }))
        .await;
        manager
            .with_client(reqwest::Client::builder().build().unwrap())
            .unwrap();
        manager.configure_client(test_client_config()).unwrap();
        let authorization_url = manager.get_authorization_url(&[]).await.unwrap();
        let state = Url::parse(&authorization_url)
            .unwrap()
            .query_pairs()
            .find(|(name, _)| name == "state")
            .unwrap()
            .1
            .into_owned();

        manager
            .exchange_code_for_token("authorization-code", &state)
            .await
            .unwrap();

        assert!(
            final_endpoint_hit.load(Ordering::SeqCst),
            "with_client path should follow redirects on token exchange"
        );
    }

    async fn start_token_server() -> (String, Arc<std::sync::Mutex<Option<String>>>) {
        start_token_server_with_body(
            r#"{"access_token":"new-token","token_type":"Bearer","expires_in":3600}"#,
        )
        .await
    }

    async fn start_token_server_with_body(
        response_body: &'static str,
    ) -> (String, Arc<std::sync::Mutex<Option<String>>>) {
        use axum::{Router, body::Body, http::Response, routing::post};
        let captured: Arc<std::sync::Mutex<Option<String>>> = Arc::new(std::sync::Mutex::new(None));
        let captured_clone = Arc::clone(&captured);

        let app = Router::new().route(
            "/token",
            post(move |body: axum::body::Bytes| {
                let cap = Arc::clone(&captured_clone);
                async move {
                    *cap.lock().unwrap() = Some(String::from_utf8(body.to_vec()).unwrap());
                    Response::builder()
                        .status(200)
                        .header("content-type", "application/json")
                        .body(Body::from(response_body))
                        .unwrap()
                }
            }),
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        (format!("http://{}", addr), captured)
    }

    #[tokio::test]
    async fn refresh_token_sends_granted_scopes_in_request() {
        let (base_url, captured) = start_token_server().await;

        let mut manager = manager_with_metadata(Some(AuthorizationMetadata {
            authorization_endpoint: format!("{}/authorize", base_url),
            token_endpoint: format!("{}/token", base_url),
            ..Default::default()
        }))
        .await;
        manager.configure_client(test_client_config()).unwrap();
        manager.set_refresh_scopes(["read", "write"]);

        let stored = StoredCredentials {
            client_id: "my-client".to_string(),
            token_response: Some(make_token_response_with_refresh(
                "old-token",
                "my-refresh-token",
            )),
            granted_scopes: vec!["read".to_string(), "write".to_string()],
            token_received_at: Some(AuthorizationManager::now_epoch_secs()),
            issuer: Some(format!("{base_url}/token")),
        };
        manager.credential_store.save(stored).await.unwrap();

        manager.refresh_token().await.unwrap();

        let body = captured.lock().unwrap().take().unwrap();
        let params: std::collections::HashMap<_, _> = url::form_urlencoded::parse(body.as_bytes())
            .into_owned()
            .collect();
        let scope = params
            .get("scope")
            .expect("scope should be present in refresh request");
        let mut scope_parts: Vec<&str> = scope.split_whitespace().collect();
        scope_parts.sort_unstable();
        assert_eq!(scope_parts, vec!["read", "write"]);
    }

    #[tokio::test]
    async fn refresh_token_includes_resource_parameter() {
        let (base_url, captured) = start_token_server().await;

        let mut manager = manager_with_metadata(Some(AuthorizationMetadata {
            authorization_endpoint: format!("{}/authorize", base_url),
            token_endpoint: format!("{}/token", base_url),
            ..Default::default()
        }))
        .await;
        manager.configure_client(test_client_config()).unwrap();

        let stored = StoredCredentials {
            client_id: "my-client".to_string(),
            token_response: Some(make_token_response_with_refresh(
                "old-token",
                "my-refresh-token",
            )),
            granted_scopes: vec![],
            token_received_at: Some(AuthorizationManager::now_epoch_secs()),
            issuer: Some(format!("{base_url}/token")),
        };
        manager.credential_store.save(stored).await.unwrap();

        manager.refresh_token().await.unwrap();

        let body = captured.lock().unwrap().take().unwrap();
        let params: std::collections::HashMap<_, _> = url::form_urlencoded::parse(body.as_bytes())
            .into_owned()
            .collect();
        assert_eq!(
            params.get("resource").map(String::as_str),
            Some("http://localhost/"),
            "refresh requests must carry the RFC 8707 resource parameter, got body: {body}"
        );
    }

    #[tokio::test]
    async fn refresh_token_does_not_add_ungranted_offline_access() {
        let (base_url, captured) = start_token_server().await;

        let mut manager = manager_with_metadata(Some(AuthorizationMetadata {
            authorization_endpoint: format!("{}/authorize", base_url),
            token_endpoint: format!("{}/token", base_url),
            scopes_supported: Some(vec!["read".to_string(), "offline_access".to_string()]),
            ..Default::default()
        }))
        .await;
        manager.configure_client(test_client_config()).unwrap();
        manager.set_refresh_scopes(["read"]);

        let stored = StoredCredentials {
            client_id: "my-client".to_string(),
            token_response: Some(make_token_response_with_refresh(
                "old-token",
                "my-refresh-token",
            )),
            granted_scopes: vec!["read".to_string()],
            token_received_at: Some(AuthorizationManager::now_epoch_secs()),
            issuer: Some(format!("{base_url}/token")),
        };
        manager.credential_store.save(stored).await.unwrap();

        manager.refresh_token().await.unwrap();

        let body = captured.lock().unwrap().take().unwrap();
        let params: std::collections::HashMap<_, _> = url::form_urlencoded::parse(body.as_bytes())
            .into_owned()
            .collect();
        let scope = params
            .get("scope")
            .expect("scope should be present in refresh request");
        let mut scope_parts: Vec<&str> = scope.split_whitespace().collect();
        scope_parts.sort_unstable();
        assert_eq!(scope_parts, vec!["read"]);
    }

    #[tokio::test]
    async fn refresh_token_keeps_offline_access_when_it_was_granted() {
        let (base_url, captured) = start_token_server().await;

        let mut manager = manager_with_metadata(Some(AuthorizationMetadata {
            authorization_endpoint: format!("{}/authorize", base_url),
            token_endpoint: format!("{}/token", base_url),
            scopes_supported: Some(vec!["read".to_string(), "offline_access".to_string()]),
            ..Default::default()
        }))
        .await;
        manager.configure_client(test_client_config()).unwrap();
        manager.set_refresh_scopes(["read", "offline_access"]);

        let stored = StoredCredentials {
            client_id: "my-client".to_string(),
            token_response: Some(make_token_response_with_refresh(
                "old-token",
                "my-refresh-token",
            )),
            granted_scopes: vec!["read".to_string(), "offline_access".to_string()],
            token_received_at: Some(AuthorizationManager::now_epoch_secs()),
            issuer: Some(format!("{base_url}/token")),
        };
        manager.credential_store.save(stored).await.unwrap();

        manager.refresh_token().await.unwrap();

        let body = captured.lock().unwrap().take().unwrap();
        let params: std::collections::HashMap<_, _> = url::form_urlencoded::parse(body.as_bytes())
            .into_owned()
            .collect();
        let scope = params
            .get("scope")
            .expect("scope should be present in refresh request");
        let mut scope_parts: Vec<&str> = scope.split_whitespace().collect();
        scope_parts.sort_unstable();
        assert_eq!(scope_parts, vec!["offline_access", "read"]);
    }

    #[tokio::test]
    async fn refresh_token_omits_scope_when_granted_scopes_is_empty() {
        let (base_url, captured) = start_token_server().await;

        let mut manager = manager_with_metadata(Some(AuthorizationMetadata {
            authorization_endpoint: format!("{}/authorize", base_url),
            token_endpoint: format!("{}/token", base_url),
            ..Default::default()
        }))
        .await;
        manager.configure_client(test_client_config()).unwrap();

        let stored = StoredCredentials {
            client_id: "my-client".to_string(),
            token_response: Some(make_token_response_with_refresh(
                "old-token",
                "my-refresh-token",
            )),
            granted_scopes: vec![],
            token_received_at: Some(AuthorizationManager::now_epoch_secs()),
            issuer: Some(format!("{base_url}/token")),
        };
        manager.credential_store.save(stored).await.unwrap();

        manager.refresh_token().await.unwrap();

        let body = captured.lock().unwrap().take().unwrap();
        let params: std::collections::HashMap<_, _> = url::form_urlencoded::parse(body.as_bytes())
            .into_owned()
            .collect();
        assert!(
            !params.contains_key("scope"),
            "scope should be absent when granted_scopes is empty, body: {body}"
        );
    }

    #[tokio::test]
    async fn refresh_token_omits_scope_unless_caller_sets_one() {
        let (base_url, captured) = start_token_server().await;

        let mut manager = manager_with_metadata(Some(AuthorizationMetadata {
            authorization_endpoint: format!("{}/authorize", base_url),
            token_endpoint: format!("{}/token", base_url),
            ..Default::default()
        }))
        .await;
        manager.configure_client(test_client_config()).unwrap();

        // The token response recorded these scopes. That must not put `scope`
        // on the refresh by itself: Salesforce rejects the parameter, and
        // RFC 6749 §6 says omitting it keeps the original grant.
        let stored = StoredCredentials {
            client_id: "my-client".to_string(),
            token_response: Some(make_token_response_with_refresh(
                "old-token",
                "my-refresh-token",
            )),
            granted_scopes: vec!["mcp_api".to_string(), "refresh_token".to_string()],
            token_received_at: Some(AuthorizationManager::now_epoch_secs()),
            issuer: Some(format!("{base_url}/token")),
        };
        manager.credential_store.save(stored).await.unwrap();

        manager.refresh_token().await.unwrap();

        let body = captured.lock().unwrap().take().unwrap();
        let params: std::collections::HashMap<_, _> = url::form_urlencoded::parse(body.as_bytes())
            .into_owned()
            .collect();
        assert!(
            !params.contains_key("scope"),
            "scope should be absent when the caller did not set one, body: {body}"
        );
    }

    async fn manager_with_grant(base_url: &str, grant: &[&str]) -> AuthorizationManager {
        let mut manager = manager_with_metadata(Some(AuthorizationMetadata {
            authorization_endpoint: format!("{}/authorize", base_url),
            token_endpoint: format!("{}/token", base_url),
            ..Default::default()
        }))
        .await;
        manager.configure_client(test_client_config()).unwrap();
        let stored = StoredCredentials {
            client_id: "my-client".to_string(),
            token_response: Some(make_token_response_with_refresh(
                "old-token",
                "my-refresh-token",
            )),
            granted_scopes: grant.iter().map(|s| s.to_string()).collect(),
            token_received_at: Some(AuthorizationManager::now_epoch_secs()),
            issuer: Some(format!("{base_url}/token")),
        };
        manager.credential_store.save(stored).await.unwrap();
        manager
    }

    #[tokio::test]
    async fn refresh_fails_when_no_refresh_scope_is_in_the_grant() {
        let (base_url, captured) = start_token_server().await;
        let mut manager = manager_with_grant(&base_url, &["read", "write"]).await;
        manager.set_refresh_scopes(["admin"]);

        let err = manager.refresh_token().await.unwrap_err();
        assert!(
            matches!(err, AuthError::TokenRefreshFailed(_)),
            "unexpected error: {err:?}"
        );
        assert!(
            captured.lock().unwrap().is_none(),
            "no refresh request should be sent"
        );
    }

    #[tokio::test]
    async fn server_narrowed_refresh_keeps_original_grant() {
        let (base_url, _captured) = start_token_server_with_body(
            r#"{"access_token":"new-token","token_type":"Bearer","expires_in":3600,"scope":"read"}"#,
        )
        .await;
        let manager = manager_with_grant(&base_url, &["read", "write"]).await;

        manager.refresh_token().await.unwrap();

        let saved = manager.credential_store.load().await.unwrap().unwrap();
        assert_eq!(
            saved.granted_scopes,
            vec!["read".to_string(), "write".to_string()]
        );
        assert_eq!(
            *manager.current_scopes.read().await,
            vec!["read".to_string()]
        );
    }

    #[tokio::test]
    async fn subset_refresh_keeps_unknown_grant_unknown() {
        let (base_url, _captured) = start_token_server_with_body(
            r#"{"access_token":"new-token","token_type":"Bearer","expires_in":3600,"scope":"read"}"#,
        )
        .await;
        let mut manager = manager_with_grant(&base_url, &[]).await;
        manager.set_refresh_scopes(["read"]);

        manager.refresh_token().await.unwrap();

        let saved = manager.credential_store.load().await.unwrap().unwrap();
        assert!(
            saved.granted_scopes.is_empty(),
            "{:?}",
            saved.granted_scopes
        );

        // a later refresh for a different scope is still sent, not rejected locally
        manager.set_refresh_scopes(["write"]);
        manager.refresh_token().await.unwrap();
    }

    #[tokio::test]
    async fn narrowed_refresh_keeps_original_grant() {
        let (base_url, captured) = start_token_server().await;

        let mut manager = manager_with_metadata(Some(AuthorizationMetadata {
            authorization_endpoint: format!("{}/authorize", base_url),
            token_endpoint: format!("{}/token", base_url),
            ..Default::default()
        }))
        .await;
        manager.configure_client(test_client_config()).unwrap();
        manager.set_refresh_scopes(["read"]);

        let stored = StoredCredentials {
            client_id: "my-client".to_string(),
            token_response: Some(make_token_response_with_refresh(
                "old-token",
                "my-refresh-token",
            )),
            granted_scopes: vec!["read".to_string(), "write".to_string()],
            token_received_at: Some(AuthorizationManager::now_epoch_secs()),
            issuer: Some(format!("{base_url}/token")),
        };
        manager.credential_store.save(stored).await.unwrap();

        manager.refresh_token().await.unwrap();
        captured.lock().unwrap().take();

        let saved = manager.credential_store.load().await.unwrap().unwrap();
        assert_eq!(
            saved.granted_scopes,
            vec!["read".to_string(), "write".to_string()],
            "a narrowed refresh must not shrink the stored grant"
        );

        // A later refresh can still ask for the full grant.
        manager.set_refresh_scopes(["read", "write"]);
        manager.refresh_token().await.unwrap();
        let body = captured.lock().unwrap().take().unwrap();
        let params: std::collections::HashMap<_, _> = url::form_urlencoded::parse(body.as_bytes())
            .into_owned()
            .collect();
        assert_eq!(params.get("scope").map(String::as_str), Some("read write"));
    }

    #[tokio::test]
    async fn refresh_token_preserves_existing_refresh_token_when_response_omits_it() {
        use oauth2::TokenResponse;
        // start_token_server returns a response without a refresh_token, matching
        // an authorization server that does not rotate refresh tokens on refresh.
        let (base_url, _captured) = start_token_server().await;

        let mut manager = manager_with_metadata(Some(AuthorizationMetadata {
            authorization_endpoint: format!("{}/authorize", base_url),
            token_endpoint: format!("{}/token", base_url),
            ..Default::default()
        }))
        .await;
        manager.configure_client(test_client_config()).unwrap();

        let stored = StoredCredentials {
            client_id: "my-client".to_string(),
            token_response: Some(make_token_response_with_refresh(
                "old-token",
                "my-refresh-token",
            )),
            granted_scopes: vec![],
            token_received_at: Some(AuthorizationManager::now_epoch_secs()),
            issuer: Some(format!("{base_url}/token")),
        };
        manager.credential_store.save(stored).await.unwrap();

        let result = manager.refresh_token().await.unwrap();
        assert_eq!(
            result.refresh_token().map(|t| t.secret().as_str()),
            Some("my-refresh-token"),
            "returned response should keep the previous refresh token"
        );

        let reloaded = manager
            .credential_store
            .load()
            .await
            .unwrap()
            .unwrap()
            .token_response
            .unwrap();
        assert_eq!(
            reloaded.refresh_token().map(|t| t.secret().as_str()),
            Some("my-refresh-token"),
            "stored credentials should keep the previous refresh token"
        );
    }

    #[tokio::test]
    async fn refresh_token_replaces_refresh_token_when_response_includes_new_one() {
        use axum::{Router, body::Body, http::Response, routing::post};
        use oauth2::TokenResponse;

        let app = Router::new().route(
            "/token",
            post(|| async {
                Response::builder()
                    .status(200)
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"access_token":"new-token","token_type":"Bearer","expires_in":3600,"refresh_token":"rotated-refresh-token"}"#,
                    ))
                    .unwrap()
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let base_url = format!("http://{}", addr);

        let mut manager = manager_with_metadata(Some(AuthorizationMetadata {
            authorization_endpoint: format!("{}/authorize", base_url),
            token_endpoint: format!("{}/token", base_url),
            ..Default::default()
        }))
        .await;
        manager.configure_client(test_client_config()).unwrap();

        let stored = StoredCredentials {
            client_id: "my-client".to_string(),
            token_response: Some(make_token_response_with_refresh(
                "old-token",
                "my-refresh-token",
            )),
            granted_scopes: vec![],
            token_received_at: Some(AuthorizationManager::now_epoch_secs()),
            issuer: Some(format!("{base_url}/token")),
        };
        manager.credential_store.save(stored).await.unwrap();

        let result = manager.refresh_token().await.unwrap();
        assert_eq!(
            result.refresh_token().map(|t| t.secret().as_str()),
            Some("rotated-refresh-token"),
            "a rotated refresh token from the response should replace the old one"
        );
    }

    #[derive(Clone)]
    struct RefreshStore {
        credentials: InMemoryCredentialStore,
        lock: Arc<Mutex<()>>,
        events: Arc<StdMutex<Vec<&'static str>>>,
        rejected_credentials: Arc<StdMutex<Option<StoredCredentials>>>,
        guard_requested: Arc<Semaphore>,
        save_started: Arc<Semaphore>,
        save_gate: Option<Arc<Semaphore>>,
        fail_at: Option<&'static str>,
    }

    struct ObservedRefreshGuard {
        _lock: OwnedMutexGuard<()>,
        events: Arc<StdMutex<Vec<&'static str>>>,
    }

    impl Drop for ObservedRefreshGuard {
        fn drop(&mut self) {
            self.events.lock().unwrap().push("release");
        }
    }

    #[async_trait::async_trait]
    impl CredentialStore for RefreshStore {
        async fn load(&self) -> Result<Option<StoredCredentials>, AuthError> {
            self.events.lock().unwrap().push("load");
            if self.fail_at == Some("load") {
                return Err(AuthError::CredentialStoreError("load failed".into()));
            }
            self.credentials.load().await
        }

        async fn save(&self, credentials: StoredCredentials) -> Result<(), AuthError> {
            self.events.lock().unwrap().push("save");
            self.save_started.add_permits(1);
            if let Some(gate) = &self.save_gate {
                gate.acquire().await.unwrap().forget();
            }
            if self.fail_at == Some("save") {
                return Err(AuthError::CredentialStoreError("save failed".into()));
            }
            self.credentials.save(credentials).await?;
            self.events.lock().unwrap().push("saved");
            Ok(())
        }

        async fn clear(&self) -> Result<(), AuthError> {
            self.credentials.clear().await
        }

        async fn on_refresh_token_rejected(
            &self,
            credentials: &StoredCredentials,
        ) -> Result<(), AuthError> {
            assert!(self.lock.try_lock().is_err());
            self.events.lock().unwrap().push("rejected");
            *self.rejected_credentials.lock().unwrap() = Some(credentials.clone());
            if self.fail_at == Some("rejected") {
                return Err(AuthError::CredentialStoreError("rejection failed".into()));
            }
            Ok(())
        }

        async fn acquire_refresh_guard(&self) -> Result<Option<CredentialRefreshGuard>, AuthError> {
            self.events.lock().unwrap().push("acquire");
            self.guard_requested.add_permits(1);
            if self.fail_at == Some("guard") {
                return Err(AuthError::CredentialStoreError("guard failed".into()));
            }
            let lock = self.lock.clone().lock_owned().await;
            self.events.lock().unwrap().push("acquired");
            Ok(Some(CredentialRefreshGuard::new(ObservedRefreshGuard {
                _lock: lock,
                events: self.events.clone(),
            })))
        }
    }

    async fn refresh_store() -> RefreshStore {
        let credentials = StoredCredentials::new(
            "my-client".into(),
            Some(make_token_response_with_refresh("old-token", "old-refresh")),
            vec!["read".into()],
            Some(AuthorizationManager::now_epoch_secs()),
        )
        .with_issuer(Some("https://auth.example.com/token".into()));
        let credential_store = InMemoryCredentialStore::new();
        credential_store.save(credentials).await.unwrap();
        RefreshStore {
            credentials: credential_store,
            lock: Arc::new(Mutex::new(())),
            events: Arc::new(StdMutex::new(Vec::new())),
            rejected_credentials: Arc::new(StdMutex::new(None)),
            guard_requested: Arc::new(Semaphore::new(0)),
            save_started: Arc::new(Semaphore::new(0)),
            save_gate: None,
            fail_at: None,
        }
    }

    struct RefreshHttpClient {
        recording: RecordingOAuthHttpClient,
        events: Arc<StdMutex<Vec<&'static str>>>,
    }

    impl OAuthHttpClient for RefreshHttpClient {
        fn execute(&self, request: OAuthHttpRequest) -> OAuthHttpClientFuture<'_> {
            self.events.lock().unwrap().push("provider");
            self.recording.execute(request)
        }
    }

    fn refresh_http_client(store: &RefreshStore) -> Arc<RefreshHttpClient> {
        Arc::new(RefreshHttpClient {
            recording: RecordingOAuthHttpClient::with_responses(
                [
                    ("new-token", "new-refresh"),
                    ("latest-token", "latest-refresh"),
                ]
                .into_iter()
                .map(|(access, refresh)| {
                    http_response(
                        200,
                        serde_json::json!({
                            "access_token": access, "token_type": "Bearer",
                            "expires_in": 3600, "refresh_token": refresh
                        }),
                    )
                })
                .collect(),
            ),
            events: store.events.clone(),
        })
    }

    fn refresh_error_http_client(store: &RefreshStore, error: &str) -> Arc<RefreshHttpClient> {
        Arc::new(RefreshHttpClient {
            recording: RecordingOAuthHttpClient::with_responses(vec![http_response(
                400,
                serde_json::json!({"error": error}),
            )]),
            events: store.events.clone(),
        })
    }

    async fn refresh_manager(
        store: RefreshStore,
        http_client: Arc<RefreshHttpClient>,
    ) -> AuthorizationManager {
        let mut manager = AuthorizationManager::new_with_oauth_http_client(
            "https://mcp.example.com/mcp",
            http_client,
        )
        .await
        .unwrap();
        manager.set_metadata(AuthorizationMetadata {
            authorization_endpoint: "https://auth.example.com/authorize".into(),
            token_endpoint: "https://auth.example.com/token".into(),
            ..Default::default()
        });
        manager.configure_client(test_client_config()).unwrap();
        manager.set_credential_store(store);
        *manager.current_scopes.write().await = vec!["cached".into()];
        manager
    }

    async fn wait_for_permits(semaphore: &Semaphore, count: u32) {
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            semaphore.acquire_many(count),
        )
        .await
        .unwrap()
        .unwrap()
        .forget();
    }

    #[tokio::test]
    async fn refresh_guard_spans_load_exchange_and_completed_save() {
        let store = refresh_store().await;
        let manager = refresh_manager(store.clone(), refresh_http_client(&store)).await;

        manager.refresh_token().await.unwrap();

        assert_eq!(
            *store.events.lock().unwrap(),
            [
                "acquire", "acquired", "load", "provider", "save", "saved", "release"
            ]
        );
        let saved = store.credentials.load().await.unwrap().unwrap();
        assert_eq!(
            saved
                .token_response
                .unwrap()
                .refresh_token()
                .unwrap()
                .secret(),
            "new-refresh"
        );
        assert_eq!(saved.granted_scopes, ["read"]);
        assert!(store.lock.try_lock().is_ok());
    }

    #[rstest]
    #[case(None)]
    #[case(Some("rejected"))]
    #[tokio::test]
    async fn rejected_refresh_notifies_store_with_attempted_credentials_under_guard(
        #[case] fail_at: Option<&'static str>,
    ) {
        let mut store = refresh_store().await;
        store.fail_at = fail_at;
        let attempted = store.credentials.load().await.unwrap();
        let http_client = refresh_error_http_client(&store, "invalid_grant");
        let manager = refresh_manager(store.clone(), http_client.clone()).await;

        let error = manager.refresh_token().await.unwrap_err();

        assert!(matches!(error, AuthError::TokenRefreshRejected(_)));
        assert_eq!(
            serde_json::to_value(&*store.rejected_credentials.lock().unwrap()).unwrap(),
            serde_json::to_value(attempted).unwrap()
        );
        assert_eq!(
            *store.events.lock().unwrap(),
            [
                "acquire", "acquired", "load", "provider", "rejected", "release"
            ]
        );
        assert_eq!(http_client.recording.requests().len(), 1);
        assert!(store.lock.try_lock().is_ok());
    }

    #[tokio::test]
    async fn get_access_token_requires_reauth_when_rejection_callback_fails() {
        let mut store = refresh_store().await;
        store.fail_at = Some("rejected");
        let mut credentials = store.credentials.load().await.unwrap().unwrap();
        credentials
            .token_response
            .as_mut()
            .unwrap()
            .set_expires_in(Some(&std::time::Duration::ZERO));
        store.credentials.save(credentials).await.unwrap();
        let http_client = refresh_error_http_client(&store, "invalid_grant");
        let manager = refresh_manager(store.clone(), http_client.clone()).await;

        assert!(matches!(
            manager.get_access_token().await,
            Err(AuthError::AuthorizationRequired)
        ));

        assert_eq!(
            *store.events.lock().unwrap(),
            [
                "load", "acquire", "acquired", "load", "provider", "rejected", "release"
            ]
        );
        assert_eq!(http_client.recording.requests().len(), 1);
        assert!(store.lock.try_lock().is_ok());
    }

    #[tokio::test]
    async fn transient_refresh_failure_does_not_notify_store_of_rejection() {
        let store = refresh_store().await;
        let http_client = refresh_error_http_client(&store, "temporarily_unavailable");
        let manager = refresh_manager(store.clone(), http_client).await;

        assert!(matches!(
            manager.refresh_token().await,
            Err(AuthError::TokenRefreshFailed(_))
        ));

        assert!(store.rejected_credentials.lock().unwrap().is_none());
        assert_eq!(
            *store.events.lock().unwrap(),
            ["acquire", "acquired", "load", "provider", "release"]
        );
        assert!(store.lock.try_lock().is_ok());
    }

    #[tokio::test]
    async fn concurrent_refreshes_wait_for_save_and_use_the_latest_token() {
        let mut store = refresh_store().await;
        let save_gate = Arc::new(Semaphore::new(0));
        store.save_gate = Some(save_gate.clone());
        let http_client = refresh_http_client(&store);
        let first_manager = refresh_manager(store.clone(), http_client.clone()).await;
        let second_manager = refresh_manager(store.clone(), http_client.clone()).await;

        let first = tokio::spawn(async move { first_manager.refresh_token().await });
        wait_for_permits(&store.save_started, 1).await;
        let second = tokio::spawn(async move { second_manager.refresh_token().await });
        wait_for_permits(&store.guard_requested, 2).await;
        assert_eq!(http_client.recording.requests().len(), 1);
        assert!(store.lock.try_lock().is_err());

        save_gate.add_permits(2);
        let (first, second) = tokio::join!(first, second);
        assert_eq!(first.unwrap().unwrap().access_token().secret(), "new-token");
        assert_eq!(
            second.unwrap().unwrap().access_token().secret(),
            "latest-token"
        );
        let refresh_tokens: Vec<String> = http_client
            .recording
            .requests()
            .iter()
            .map(|request| {
                url::form_urlencoded::parse(&request.body)
                    .find_map(|(key, value)| (key == "refresh_token").then(|| value.into_owned()))
                    .unwrap()
            })
            .collect();
        assert_eq!(refresh_tokens, ["old-refresh", "new-refresh"]);
        let saved = store.credentials.load().await.unwrap().unwrap();
        assert_eq!(
            saved
                .token_response
                .unwrap()
                .refresh_token()
                .unwrap()
                .secret(),
            "latest-refresh"
        );
        assert!(store.lock.try_lock().is_ok());
    }

    #[tokio::test]
    async fn refresh_rejects_credentials_for_another_client() {
        let store = refresh_store().await;
        let mut credentials = store.credentials.load().await.unwrap().unwrap();
        credentials.client_id = "other-client".into();
        store.credentials.save(credentials).await.unwrap();
        let http_client = refresh_http_client(&store);
        let manager = refresh_manager(store.clone(), http_client.clone()).await;

        assert!(matches!(
            manager.refresh_token().await,
            Err(AuthError::AuthorizationRequired)
        ));
        assert!(http_client.recording.requests().is_empty());
        assert!(store.lock.try_lock().is_ok());
    }

    /// `refresh_manager`, with its client configured for `metadata` instead.
    async fn refresh_manager_configured_for(
        store: RefreshStore,
        http_client: Arc<RefreshHttpClient>,
        metadata: AuthorizationMetadata,
    ) -> AuthorizationManager {
        let mut manager = refresh_manager(store, http_client).await;
        manager.set_metadata(metadata);
        manager.configure_client(test_client_config()).unwrap();
        manager
    }

    #[rstest]
    #[case::metadata_with_another_issuer(
        Some("https://old.example.com"),
        Some("https://auth.example.com")
    )]
    #[case::metadata_without_an_issuer(Some("https://old.example.com"), None)]
    #[case::only_the_token_endpoint_matches(
        Some("https://auth.example.com/token"),
        Some("https://evil.example.com")
    )]
    #[case::no_recorded_issuer(None, Some("https://auth.example.com"))]
    #[case::no_recorded_issuer_and_metadata_without_one(None, None)]
    #[tokio::test]
    async fn refresh_requires_authorization_unless_stored_issuer_matches(
        #[case] stored_issuer: Option<&str>,
        #[case] metadata_issuer: Option<&str>,
    ) {
        let store = refresh_store().await;
        let credentials = store
            .credentials
            .load()
            .await
            .unwrap()
            .unwrap()
            .with_issuer(stored_issuer.map(str::to_string));
        store.credentials.save(credentials.clone()).await.unwrap();
        let http_client = refresh_http_client(&store);
        let manager = refresh_manager_configured_for(
            store.clone(),
            http_client.clone(),
            auth_server_metadata(metadata_issuer),
        )
        .await;

        assert!(matches!(
            manager.refresh_token().await,
            Err(AuthError::AuthorizationRequired)
        ));
        assert!(http_client.recording.requests().is_empty());
        assert_eq!(
            serde_json::to_value(store.credentials.load().await.unwrap()).unwrap(),
            serde_json::to_value(Some(credentials)).unwrap()
        );
        assert!(store.lock.try_lock().is_ok());
    }

    #[tokio::test]
    async fn refresh_records_the_server_the_client_was_configured_with() {
        let store = refresh_store().await;
        let credentials = store
            .credentials
            .load()
            .await
            .unwrap()
            .unwrap()
            .with_issuer(Some("https://auth.example.com".into()));
        store.credentials.save(credentials).await.unwrap();
        let http_client = refresh_http_client(&store);
        let mut manager = refresh_manager_configured_for(
            store.clone(),
            http_client.clone(),
            auth_server_metadata(Some("https://auth.example.com")),
        )
        .await;
        // the client keeps the endpoints it was configured with
        manager.set_metadata(AuthorizationMetadata {
            authorization_endpoint: "https://new.example.com/authorize".into(),
            token_endpoint: "https://new.example.com/token".into(),
            issuer: Some("https://new.example.com".into()),
            ..Default::default()
        });

        manager.refresh_token().await.unwrap();

        let saved = store.credentials.load().await.unwrap().unwrap();
        assert_eq!(
            (
                requested_uris(&http_client.recording),
                saved.issuer.as_deref()
            ),
            (
                vec!["https://auth.example.com/token".to_string()],
                Some("https://auth.example.com")
            )
        );
    }

    #[tokio::test]
    async fn refresh_records_the_token_endpoint_when_metadata_has_no_issuer() {
        let store = refresh_store().await;
        let manager = refresh_manager(store.clone(), refresh_http_client(&store)).await;

        manager.refresh_token().await.unwrap();

        let saved = store.credentials.load().await.unwrap().unwrap();
        assert_eq!(
            saved.issuer.as_deref(),
            Some("https://auth.example.com/token")
        );
    }

    #[tokio::test]
    async fn refresh_rejects_credentials_for_another_client_without_a_guard() {
        let (base_url, captured) = start_token_server().await;
        let mut manager = manager_with_metadata(Some(AuthorizationMetadata {
            authorization_endpoint: format!("{base_url}/authorize"),
            token_endpoint: format!("{base_url}/token"),
            ..Default::default()
        }))
        .await;
        manager.configure_client(test_client_config()).unwrap();
        manager
            .credential_store
            .save(StoredCredentials::new(
                "other-client".into(),
                Some(make_token_response_with_refresh("old-token", "old-refresh")),
                vec!["read".into()],
                Some(AuthorizationManager::now_epoch_secs()),
            ))
            .await
            .unwrap();

        let error = manager.refresh_token().await.unwrap_err();

        assert!(
            matches!(error, AuthError::AuthorizationRequired),
            "a client mismatch must require reauthorization, got: {error:?}"
        );
        assert!(
            captured.lock().unwrap().is_none(),
            "a client mismatch must be caught before the refresh token leaves the process"
        );
    }

    #[tokio::test]
    async fn refresh_without_a_guard_keeps_stored_scopes_when_response_omits_them() {
        // start_token_server answers without a `scope`, matching a provider that
        // grants the request in full.
        let (base_url, _captured) = start_token_server().await;
        let mut manager = manager_with_metadata(Some(AuthorizationMetadata {
            authorization_endpoint: format!("{base_url}/authorize"),
            token_endpoint: format!("{base_url}/token"),
            ..Default::default()
        }))
        .await;
        manager.configure_client(test_client_config()).unwrap();
        manager
            .credential_store
            .save(
                StoredCredentials::new(
                    "my-client".into(),
                    Some(make_token_response_with_refresh("old-token", "old-refresh")),
                    vec!["read".into()],
                    Some(AuthorizationManager::now_epoch_secs()),
                )
                .with_issuer(Some(format!("{base_url}/token"))),
            )
            .await
            .unwrap();
        *manager.current_scopes.write().await = vec!["stale".into()];

        manager.refresh_token().await.unwrap();

        let saved = manager.credential_store.load().await.unwrap().unwrap();
        assert_eq!(
            saved.granted_scopes,
            ["read"],
            "the stored grant outranks the per-process scope cache"
        );
        assert_eq!(
            manager.get_current_scopes().await,
            ["read"],
            "the refreshed grant must replace the stale scope cache"
        );
    }

    #[rstest]
    #[case("guard", 0)]
    #[case("load", 0)]
    #[case("save", 1)]
    #[tokio::test]
    async fn refresh_store_failures_release_the_guard(
        #[case] phase: &'static str,
        #[case] provider_requests: usize,
    ) {
        let mut store = refresh_store().await;
        store.fail_at = Some(phase);
        let http_client = refresh_http_client(&store);
        let manager = refresh_manager(store.clone(), http_client.clone()).await;

        assert!(matches!(manager.refresh_token().await,
            Err(AuthError::CredentialStoreError(message)) if message == format!("{phase} failed")));
        assert_eq!(http_client.recording.requests().len(), provider_requests);
        let saved = store.credentials.load().await.unwrap().unwrap();
        assert_eq!(
            saved
                .token_response
                .unwrap()
                .refresh_token()
                .unwrap()
                .secret(),
            "old-refresh"
        );
        assert!(store.lock.try_lock().is_ok());
    }

    #[tokio::test]
    async fn scope_upgrade_uses_supplied_redirect_uri_in_authorize_and_token_requests() {
        let initial_callback = "http://127.0.0.1:41001/callback";
        let upgrade_callback = "http://127.0.0.1:41002/callback";
        let mut responses = preregistered_discovery_responses();
        responses.push(http_response(
            200,
            serde_json::json!({
                "access_token": "initial-access-token",
                "token_type": "Bearer",
                "expires_in": 3600,
                "scope": "read"
            }),
        ));
        responses.push(http_response(
            200,
            serde_json::json!({
                "access_token": "upgraded-access-token",
                "token_type": "Bearer",
                "expires_in": 3600,
                "scope": "read write"
            }),
        ));
        let client = RecordingOAuthHttpClient::with_responses(responses);
        let mut oauth_state = super::OAuthState::new_with_oauth_http_client(
            "https://mcp.example.com/mcp",
            Arc::new(client.clone()),
        )
        .await
        .unwrap();

        let request = AuthorizationRequest::new(initial_callback)
            .with_preregistered_client("preregistered-client")
            .with_scopes(["read"]);
        oauth_state.start_authorization(request).await.unwrap();
        let initial_auth_url = oauth_state.get_authorization_url().await.unwrap();
        let initial_query = auth_url_query(&initial_auth_url);
        assert_eq!(
            initial_query.get("redirect_uri").map(String::as_str),
            Some(initial_callback)
        );
        let initial_csrf = initial_query.get("state").unwrap().clone();
        oauth_state
            .handle_callback("initial-code", &initial_csrf)
            .await
            .unwrap();

        let upgrade_auth_url = oauth_state
            .request_scope_upgrade("write", upgrade_callback)
            .await
            .unwrap();
        let upgrade_query = auth_url_query(&upgrade_auth_url);
        let upgrade_redirects: Vec<String> = Url::parse(&upgrade_auth_url)
            .unwrap()
            .query_pairs()
            .filter_map(|(k, v)| (k == "redirect_uri").then(|| v.into_owned()))
            .collect();
        assert_eq!(upgrade_redirects, vec![upgrade_callback]);
        let upgrade_csrf = upgrade_query.get("state").unwrap().clone();
        oauth_state
            .handle_callback("upgrade-code", &upgrade_csrf)
            .await
            .unwrap();

        let token_requests: Vec<_> = client
            .requests()
            .into_iter()
            .filter(|req| req.uri == "https://auth.example.com/token")
            .collect();
        assert_eq!(token_requests.len(), 2);
        let upgrade_form: Vec<(String, String)> =
            url::form_urlencoded::parse(&token_requests[1].body)
                .into_owned()
                .collect();
        let token_redirects: Vec<&str> = upgrade_form
            .iter()
            .filter_map(|(k, v)| (k == "redirect_uri").then_some(v.as_str()))
            .collect();
        assert_eq!(token_redirects, vec![upgrade_callback]);
    }

    #[tokio::test]
    async fn scope_upgrade_persists_redirect_uri_and_rejects_invalid_uri_without_mutation() {
        let initial_callback = "http://127.0.0.1:41001/callback";
        let upgrade_callback = "http://127.0.0.1:41002/callback";
        let mut responses = preregistered_discovery_responses();
        responses.push(http_response(
            200,
            serde_json::json!({
                "access_token": "initial-access-token",
                "token_type": "Bearer",
                "expires_in": 3600,
                "scope": "read"
            }),
        ));
        responses.push(http_response(
            200,
            serde_json::json!({
                "access_token": "upgraded-access-token",
                "token_type": "Bearer",
                "expires_in": 3600,
                "scope": "read write"
            }),
        ));
        let client = RecordingOAuthHttpClient::with_responses(responses);
        let mut oauth_state = super::OAuthState::new_with_oauth_http_client(
            "https://mcp.example.com/mcp",
            Arc::new(client.clone()),
        )
        .await
        .unwrap();

        let request = AuthorizationRequest::new(initial_callback)
            .with_preregistered_client("preregistered-client")
            .with_scopes(["read"]);
        oauth_state.start_authorization(request).await.unwrap();
        let initial_auth_url = oauth_state.get_authorization_url().await.unwrap();
        let initial_csrf = auth_url_query(&initial_auth_url)
            .get("state")
            .unwrap()
            .clone();
        oauth_state
            .handle_callback("initial-code", &initial_csrf)
            .await
            .unwrap();

        // An invalid redirect URI fails before incrementing upgrade attempts or mutating state.
        let invalid_err = oauth_state
            .request_scope_upgrade("write", "not a url")
            .await
            .unwrap_err();
        assert!(
            matches!(invalid_err, AuthError::OAuthError(_)),
            "{invalid_err:?}"
        );
        assert!(matches!(oauth_state, super::OAuthState::Authorized(_)));

        let upgrade_auth_url = oauth_state
            .request_scope_upgrade("write", upgrade_callback)
            .await
            .unwrap();
        let upgrade_csrf = auth_url_query(&upgrade_auth_url)
            .get("state")
            .unwrap()
            .clone();

        // Simulate completing the callback directly through the manager from stored PKCE state.
        let manager = match oauth_state {
            super::OAuthState::Session(session) => session.auth_manager,
            _ => panic!("expected Session state after request_scope_upgrade"),
        };
        assert_eq!(manager.get_scope_upgrade_attempts().await, 1);
        let stored = manager
            .state_store
            .load(&upgrade_csrf)
            .await
            .unwrap()
            .expect("upgrade PKCE state should record redirect_uri");
        assert_eq!(stored.redirect_uri.as_deref(), Some(upgrade_callback));
        let roundtrip: StoredAuthorizationState =
            serde_json::from_str(&serde_json::to_string(&stored).unwrap()).unwrap();
        assert_eq!(roundtrip.redirect_uri.as_deref(), Some(upgrade_callback));

        manager
            .exchange_code_for_token("upgrade-code", &upgrade_csrf)
            .await
            .unwrap();

        let token_requests: Vec<_> = client
            .requests()
            .into_iter()
            .filter(|req| req.uri == "https://auth.example.com/token")
            .collect();
        assert_eq!(token_requests.len(), 2);
        let token_redirects: Vec<String> = url::form_urlencoded::parse(&token_requests[1].body)
            .filter_map(|(k, v)| (k == "redirect_uri").then(|| v.into_owned()))
            .collect();
        assert_eq!(token_redirects, vec![upgrade_callback]);
    }

    #[tokio::test]
    async fn scope_upgrade_without_override_keeps_authorize_redirect_uri() {
        let configured_callback = "http://127.0.0.1:41001/callback";
        let mismatched_session_callback = "http://127.0.0.1:41002/callback";
        let mut responses = preregistered_discovery_responses();
        responses.push(http_response(
            200,
            serde_json::json!({
                "access_token": "initial-access-token",
                "token_type": "Bearer",
                "expires_in": 3600,
                "scope": "read"
            }),
        ));
        responses.push(http_response(
            200,
            serde_json::json!({
                "access_token": "upgraded-access-token",
                "token_type": "Bearer",
                "expires_in": 3600,
                "scope": "read write"
            }),
        ));
        let client = RecordingOAuthHttpClient::with_responses(responses);
        let mut oauth_state = super::OAuthState::new_with_oauth_http_client(
            "https://mcp.example.com/mcp",
            Arc::new(client.clone()),
        )
        .await
        .unwrap();

        let request = AuthorizationRequest::new(configured_callback)
            .with_preregistered_client("preregistered-client")
            .with_scopes(["read"]);
        oauth_state.start_authorization(request).await.unwrap();
        let initial_auth_url = oauth_state.get_authorization_url().await.unwrap();
        let initial_csrf = auth_url_query(&initial_auth_url)
            .get("state")
            .unwrap()
            .clone();
        oauth_state
            .handle_callback("initial-code", &initial_csrf)
            .await
            .unwrap();

        let manager = match oauth_state {
            super::OAuthState::Authorized(manager) => manager,
            _ => panic!("expected Authorized state after initial callback"),
        };

        // Call manager.request_scope_upgrade directly (uses configured_callback :41001),
        // then wrap in AuthorizationSession with a different redirect_uri (:41002).
        let upgrade_auth_url = manager.request_scope_upgrade("write").await.unwrap();
        let upgrade_query = auth_url_query(&upgrade_auth_url);
        assert_eq!(
            upgrade_query.get("redirect_uri").map(String::as_str),
            Some(configured_callback)
        );
        let upgrade_csrf = upgrade_query.get("state").unwrap().clone();

        let session = super::AuthorizationSession::for_scope_upgrade(
            manager,
            upgrade_auth_url,
            mismatched_session_callback,
        );
        session
            .handle_callback("upgrade-code", &upgrade_csrf)
            .await
            .unwrap();

        let token_requests: Vec<_> = client
            .requests()
            .into_iter()
            .filter(|req| req.uri == "https://auth.example.com/token")
            .collect();
        assert_eq!(token_requests.len(), 2);
        let token_redirects: Vec<String> = url::form_urlencoded::parse(&token_requests[1].body)
            .filter_map(|(k, v)| (k == "redirect_uri").then(|| v.into_owned()))
            .collect();
        assert_eq!(token_redirects, vec![configured_callback]);
    }
}
