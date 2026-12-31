use std::collections::HashMap;

use http::{HeaderName, HeaderValue};
use tracing::debug;

use crate::transport::{
    auth::{AuthClient, AuthError},
    streamable_http_client::{
        StreamableHttpClient, StreamableHttpError, StreamableHttpResponseLimits,
    },
};

impl<C> AuthClient<C>
where
    C: StreamableHttpClient + Send + Sync,
{
    /// Run `call` with a token when one is available, reacting to the
    /// server's auth verdict instead of requiring credentials up front:
    ///
    /// - no usable credentials → the request goes out unauthenticated, and a
    ///   401 propagates as [`StreamableHttpError::AuthRequired`] carrying the
    ///   `WWW-Authenticate` challenge for the caller to authorize with;
    /// - a token the server rejects (e.g. revoked) → reuse a token another
    ///   caller refreshed to, or one silent refresh, then one retry; a
    ///   replacement that is rejected as well propagates the challenge.
    /// - a refresh that fails for any other reason (credential store, network,
    ///   provider) → that error propagates so the caller can retry instead of
    ///   being sent through a new authorization.
    async fn call_reacting_to_challenges<T, F, Fut>(
        &self,
        auth_token: Option<String>,
        call: F,
    ) -> Result<T, StreamableHttpError<C::Error>>
    where
        F: Fn(Option<String>) -> Fut,
        Fut: Future<Output = Result<T, StreamableHttpError<C::Error>>>,
    {
        // Missing credentials are not an error in the reactive model: the
        // request goes out unauthenticated and the server's 401 challenge
        // drives authorization.
        let auth_token = match auth_token {
            None => match self.get_access_token().await {
                Ok(token) => Some(token),
                Err(AuthError::AuthorizationRequired) => None,
                Err(error) => return Err(error.into()),
            },
            token => token,
        };
        match call(auth_token.clone()).await {
            Err(StreamableHttpError::AuthRequired(challenge)) => {
                let Some(mut rejected) = auth_token else {
                    return Err(StreamableHttpError::AuthRequired(challenge));
                };
                let mut rejected_challenge = challenge;
                // At most one reuse and one real refresh: a caller that only
                // reused a token another request stored has not refreshed yet,
                // so a rejected replacement still gets a real attempt.
                for attempt in 0..2 {
                    let (next_token, refreshed) = {
                        let manager = self.auth_manager.lock().await;
                        match manager.try_refresh_or_reauth_guarded(&rejected).await {
                            Ok(outcome) => outcome,
                            Err(AuthError::AuthorizationRequired) => {
                                debug!(
                                    "token refresh after server rejection requires authorization"
                                );
                                return Err(StreamableHttpError::AuthRequired(rejected_challenge));
                            }
                            Err(error) => return Err(error.into()),
                        }
                    };
                    if next_token == rejected {
                        return Err(StreamableHttpError::AuthRequired(rejected_challenge));
                    }
                    match call(Some(next_token.clone())).await {
                        Ok(value) => return Ok(value),
                        Err(StreamableHttpError::AuthRequired(challenge)) => {
                            if refreshed || attempt == 1 {
                                return Err(StreamableHttpError::AuthRequired(challenge));
                            }
                            rejected = next_token;
                            rejected_challenge = challenge;
                        }
                        Err(other) => return Err(other),
                    }
                }
                unreachable!("the recovery loop returns within two attempts")
            }
            result => result,
        }
    }
}

impl<C> StreamableHttpClient for AuthClient<C>
where
    C: StreamableHttpClient + Send + Sync,
{
    type Error = C::Error;

    async fn delete_session(
        &self,
        uri: std::sync::Arc<str>,
        session_id: std::sync::Arc<str>,
        auth_token: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<(), crate::transport::streamable_http_client::StreamableHttpError<Self::Error>>
    {
        self.call_reacting_to_challenges(auth_token, |token| {
            let uri = uri.clone();
            let session_id = session_id.clone();
            let custom_headers = custom_headers.clone();
            async move {
                self.http_client
                    .delete_session(uri, session_id, token, custom_headers)
                    .await
            }
        })
        .await
    }

    async fn get_stream(
        &self,
        uri: std::sync::Arc<str>,
        session_id: Option<std::sync::Arc<str>>,
        last_event_id: Option<String>,
        auth_token: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<
        futures::stream::BoxStream<'static, Result<sse_stream::Sse, sse_stream::Error>>,
        crate::transport::streamable_http_client::StreamableHttpError<Self::Error>,
    > {
        self.call_reacting_to_challenges(auth_token, |token| {
            let uri = uri.clone();
            let session_id = session_id.clone();
            let last_event_id = last_event_id.clone();
            let custom_headers = custom_headers.clone();
            async move {
                self.http_client
                    .get_stream(uri, session_id, last_event_id, token, custom_headers)
                    .await
            }
        })
        .await
    }

    async fn get_stream_with_max_sse_event_size(
        &self,
        uri: std::sync::Arc<str>,
        session_id: Option<std::sync::Arc<str>>,
        last_event_id: Option<String>,
        auth_token: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
        max_sse_event_size: usize,
    ) -> Result<
        futures::stream::BoxStream<'static, Result<sse_stream::Sse, sse_stream::Error>>,
        crate::transport::streamable_http_client::StreamableHttpError<Self::Error>,
    > {
        self.call_reacting_to_challenges(auth_token, |token| {
            let uri = uri.clone();
            let session_id = session_id.clone();
            let last_event_id = last_event_id.clone();
            let custom_headers = custom_headers.clone();
            async move {
                self.http_client
                    .get_stream_with_max_sse_event_size(
                        uri,
                        session_id,
                        last_event_id,
                        token,
                        custom_headers,
                        max_sse_event_size,
                    )
                    .await
            }
        })
        .await
    }

    async fn post_message(
        &self,
        uri: std::sync::Arc<str>,
        message: crate::model::ClientJsonRpcMessage,
        session_id: Option<std::sync::Arc<str>>,
        auth_token: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<
        crate::transport::streamable_http_client::StreamableHttpPostResponse,
        StreamableHttpError<Self::Error>,
    > {
        self.call_reacting_to_challenges(auth_token, |token| {
            let uri = uri.clone();
            let message = message.clone();
            let session_id = session_id.clone();
            let custom_headers = custom_headers.clone();
            async move {
                self.http_client
                    .post_message(uri, message, session_id, token, custom_headers)
                    .await
            }
        })
        .await
    }

    async fn post_message_with_max_sse_event_size(
        &self,
        uri: std::sync::Arc<str>,
        message: crate::model::ClientJsonRpcMessage,
        session_id: Option<std::sync::Arc<str>>,
        auth_token: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
        max_sse_event_size: usize,
    ) -> Result<
        crate::transport::streamable_http_client::StreamableHttpPostResponse,
        StreamableHttpError<Self::Error>,
    > {
        self.call_reacting_to_challenges(auth_token, |token| {
            let uri = uri.clone();
            let message = message.clone();
            let session_id = session_id.clone();
            let custom_headers = custom_headers.clone();
            async move {
                self.http_client
                    .post_message_with_max_sse_event_size(
                        uri,
                        message,
                        session_id,
                        token,
                        custom_headers,
                        max_sse_event_size,
                    )
                    .await
            }
        })
        .await
    }

    async fn post_message_with_response_limits(
        &self,
        uri: std::sync::Arc<str>,
        message: crate::model::ClientJsonRpcMessage,
        session_id: Option<std::sync::Arc<str>>,
        auth_token: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
        limits: StreamableHttpResponseLimits,
    ) -> Result<
        crate::transport::streamable_http_client::StreamableHttpPostResponse,
        StreamableHttpError<Self::Error>,
    > {
        self.call_reacting_to_challenges(auth_token, |token| {
            let uri = uri.clone();
            let message = message.clone();
            let session_id = session_id.clone();
            let custom_headers = custom_headers.clone();
            async move {
                self.http_client
                    .post_message_with_response_limits(
                        uri,
                        message,
                        session_id,
                        token,
                        custom_headers,
                        limits,
                    )
                    .await
            }
        })
        .await
    }
}

#[cfg(all(test, feature = "transport-streamable-http-client-reqwest"))]
mod tests {
    use std::sync::{Arc, Mutex};

    use oauth2::{AccessToken, RefreshToken, basic::BasicTokenType};

    use super::*;
    use crate::transport::{
        auth::{
            AuthorizationManager, AuthorizationMetadata, CredentialRefreshGuard, CredentialStore,
            InMemoryCredentialStore, OAuthHttpClient, OAuthHttpClientFuture, OAuthHttpRequest,
            OAuthTokenResponse, StoredCredentials, VendorExtraTokenFields,
        },
        streamable_http_client::{AuthRequiredError, StreamableHttpPostResponse},
    };

    struct RefreshClient;

    impl OAuthHttpClient for RefreshClient {
        fn execute(&self, request: OAuthHttpRequest) -> OAuthHttpClientFuture<'_> {
            Box::pin(async move {
                assert_eq!(request.request.uri(), "https://auth.example.com/token");
                assert_eq!(request.request.method(), http::Method::POST);
                Ok(oauth2::http::Response::builder()
                    .status(200)
                    .header("content-type", "application/json")
                    .body(br#"{"access_token":"fresh-token","token_type":"Bearer"}"#.to_vec())
                    .unwrap())
            })
        }
    }

    type RecordedPostCall = (Option<String>, StreamableHttpResponseLimits);

    #[derive(Clone, Default)]
    struct RecordingLimitsClient {
        calls: Arc<Mutex<Vec<RecordedPostCall>>>,
    }

    impl StreamableHttpClient for RecordingLimitsClient {
        type Error = std::io::Error;

        async fn post_message(
            &self,
            _: Arc<str>,
            _: crate::model::ClientJsonRpcMessage,
            _: Option<Arc<str>>,
            _: Option<String>,
            _: HashMap<HeaderName, HeaderValue>,
        ) -> Result<StreamableHttpPostResponse, StreamableHttpError<Self::Error>> {
            panic!("response limits must not use the legacy POST method");
        }

        async fn delete_session(
            &self,
            _: Arc<str>,
            _: Arc<str>,
            _: Option<String>,
            _: HashMap<HeaderName, HeaderValue>,
        ) -> Result<(), StreamableHttpError<Self::Error>> {
            unreachable!("this test only sends POST requests")
        }

        async fn get_stream(
            &self,
            _: Arc<str>,
            _: Option<Arc<str>>,
            _: Option<String>,
            _: Option<String>,
            _: HashMap<HeaderName, HeaderValue>,
        ) -> Result<
            futures::stream::BoxStream<'static, Result<sse_stream::Sse, sse_stream::Error>>,
            StreamableHttpError<Self::Error>,
        > {
            unreachable!("this test only sends POST requests")
        }

        async fn post_message_with_response_limits(
            &self,
            uri: Arc<str>,
            message: crate::model::ClientJsonRpcMessage,
            session_id: Option<Arc<str>>,
            auth_token: Option<String>,
            custom_headers: HashMap<HeaderName, HeaderValue>,
            limits: StreamableHttpResponseLimits,
        ) -> Result<StreamableHttpPostResponse, StreamableHttpError<Self::Error>> {
            assert_eq!(uri.as_ref(), "https://mcp.example.com/mcp");
            assert_eq!(session_id.as_deref(), Some("test-session"));
            assert_eq!(serde_json::to_value(message).unwrap()["method"], "ping");
            assert_eq!(
                custom_headers.get(&HeaderName::from_static("x-test-header")),
                Some(&HeaderValue::from_static("preserved")),
            );
            let mut calls = self.calls.lock().unwrap();
            calls.push((auth_token, limits));
            if calls.len() == 1 {
                Err(StreamableHttpError::AuthRequired(AuthRequiredError::new(
                    "Bearer".into(),
                )))
            } else {
                Err(StreamableHttpError::ResponseBodyTooLarge {
                    max_size: limits.max_json_response_size,
                })
            }
        }
    }

    #[tokio::test]
    async fn response_limits_survive_auth_refresh_and_size_errors_do_not_retry() {
        let mut manager = AuthorizationManager::new_with_oauth_http_client(
            "https://mcp.example.com/mcp",
            Arc::new(RefreshClient),
        )
        .await
        .unwrap();
        manager.set_metadata(AuthorizationMetadata {
            authorization_endpoint: "https://auth.example.com/authorize".into(),
            token_endpoint: "https://auth.example.com/token".into(),
            ..Default::default()
        });
        manager.configure_client_id("client").unwrap();
        let store = InMemoryCredentialStore::new();
        let credentials = serde_json::from_value(serde_json::json!({
            "access_token": "old-token",
            "refresh_token": "refresh-token",
            "token_type": "Bearer",
        }))
        .unwrap();
        store
            .save(
                StoredCredentials::new("client".into(), Some(credentials), vec![], None)
                    .with_issuer(Some("https://auth.example.com/token".into())),
            )
            .await
            .unwrap();
        manager.set_credential_store(store);
        let recording = RecordingLimitsClient::default();
        let client = AuthClient::new(recording.clone(), manager);
        let mut headers = HashMap::new();
        headers.insert(
            HeaderName::from_static("x-test-header"),
            HeaderValue::from_static("preserved"),
        );
        let limits = StreamableHttpResponseLimits {
            max_sse_event_size: 17,
            max_json_response_size: 31,
            max_error_response_size: 13,
        };
        let result = client
            .post_message_with_response_limits(
                "https://mcp.example.com/mcp".into(),
                serde_json::from_value(
                    serde_json::json!({"jsonrpc":"2.0", "id":1, "method":"ping"}),
                )
                .unwrap(),
                Some("test-session".into()),
                None,
                headers,
                limits,
            )
            .await;
        assert!(matches!(
            result,
            Err(StreamableHttpError::ResponseBodyTooLarge { max_size: 31 })
        ));
        let calls = recording.calls.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].0.as_deref(), Some("old-token"));
        assert_eq!(calls[1].0.as_deref(), Some("fresh-token"));
        for (_, observed) in calls.iter() {
            assert_eq!(observed.max_sse_event_size, 17);
            assert_eq!(observed.max_json_response_size, 31);
            assert_eq!(observed.max_error_response_size, 13);
        }
    }

    struct UnavailableStore;

    #[async_trait::async_trait]
    impl CredentialStore for UnavailableStore {
        async fn load(&self) -> Result<Option<StoredCredentials>, AuthError> {
            unreachable!("guard failure must stop the credential load")
        }

        async fn save(&self, _: StoredCredentials) -> Result<(), AuthError> {
            unreachable!("guard failure must stop the credential save")
        }

        async fn clear(&self) -> Result<(), AuthError> {
            unreachable!("refresh must not clear credentials")
        }

        async fn acquire_refresh_guard(&self) -> Result<Option<CredentialRefreshGuard>, AuthError> {
            Err(AuthError::CredentialStoreError("guard unavailable".into()))
        }
    }

    #[tokio::test]
    async fn reactive_refresh_preserves_credential_store_failure() {
        let mut manager = AuthorizationManager::new("https://mcp.example.com/mcp")
            .await
            .unwrap();
        manager.set_metadata(AuthorizationMetadata {
            authorization_endpoint: "https://auth.example.com/authorize".into(),
            token_endpoint: "https://auth.example.com/token".into(),
            ..Default::default()
        });
        manager.configure_client_id("client").unwrap();
        manager.set_credential_store(UnavailableStore);
        let client = AuthClient::new(reqwest::Client::new(), manager);

        let error = client
            .call_reacting_to_challenges(Some("old-token".into()), |_| async {
                Err::<(), _>(StreamableHttpError::AuthRequired(AuthRequiredError::new(
                    "Bearer".into(),
                )))
            })
            .await
            .unwrap_err();

        assert!(matches!(error,
            StreamableHttpError::Auth(AuthError::CredentialStoreError(message))
                if message == "guard unavailable"));
    }

    struct UnreachableTokenEndpoint;

    impl OAuthHttpClient for UnreachableTokenEndpoint {
        fn execute(&self, _: OAuthHttpRequest) -> OAuthHttpClientFuture<'_> {
            Box::pin(async { Err("token endpoint unreachable".into()) })
        }
    }

    struct RejectingTokenEndpoint;

    impl OAuthHttpClient for RejectingTokenEndpoint {
        fn execute(&self, _: OAuthHttpRequest) -> OAuthHttpClientFuture<'_> {
            Box::pin(async {
                Ok(oauth2::http::Response::builder()
                    .status(400)
                    .header("content-type", "application/json")
                    .body(br#"{"error":"invalid_grant"}"#.to_vec())
                    .unwrap())
            })
        }
    }

    /// A manager holding a refresh token the given token endpoint will answer for.
    async fn manager_with_stored_refresh_token(
        token_endpoint: Arc<dyn OAuthHttpClient>,
    ) -> AuthorizationManager {
        let mut manager = AuthorizationManager::new_with_oauth_http_client(
            "https://mcp.example.com/mcp",
            token_endpoint,
        )
        .await
        .unwrap();
        manager.set_metadata(AuthorizationMetadata {
            authorization_endpoint: "https://auth.example.com/authorize".into(),
            token_endpoint: "https://auth.example.com/token".into(),
            ..Default::default()
        });
        manager.configure_client_id("client").unwrap();

        let mut token_response = OAuthTokenResponse::new(
            AccessToken::new("old-token".into()),
            BasicTokenType::Bearer,
            VendorExtraTokenFields::default(),
        );
        token_response.set_refresh_token(Some(RefreshToken::new("stored-refresh".into())));
        let store = InMemoryCredentialStore::new();
        store
            .save(
                StoredCredentials::new("client".into(), Some(token_response), vec![], None)
                    .with_issuer(Some("https://auth.example.com/token".into())),
            )
            .await
            .unwrap();
        manager.set_credential_store(store);
        manager
    }

    /// Drive one call whose server answer is a 401 challenge.
    async fn challenge_once(manager: AuthorizationManager) -> StreamableHttpError<reqwest::Error> {
        AuthClient::new(reqwest::Client::new(), manager)
            .call_reacting_to_challenges(Some("old-token".into()), |_| async {
                Err::<(), _>(StreamableHttpError::AuthRequired(AuthRequiredError::new(
                    "Bearer".into(),
                )))
            })
            .await
            .unwrap_err()
    }

    #[tokio::test]
    async fn reactive_refresh_propagates_retryable_refresh_failure() {
        let manager = manager_with_stored_refresh_token(Arc::new(UnreachableTokenEndpoint)).await;

        let error = challenge_once(manager).await;

        assert!(
            matches!(
                error,
                StreamableHttpError::Auth(AuthError::TokenRefreshFailed(_))
            ),
            "a retryable refresh failure must reach the caller instead of asking for a new authorization, got: {error:?}"
        );
    }

    #[tokio::test]
    async fn reactive_refresh_reports_a_rejected_refresh_token_as_a_challenge() {
        let manager = manager_with_stored_refresh_token(Arc::new(RejectingTokenEndpoint)).await;

        let error = challenge_once(manager).await;

        assert!(
            matches!(error, StreamableHttpError::AuthRequired(_)),
            "a definitively rejected refresh token must surface the challenge, got: {error:?}"
        );
    }

    /// Another caller already refreshed while this request was in flight: the
    /// retry uses that stored token and does not refresh (and rotate) again.
    #[tokio::test]
    async fn reactive_retry_reuses_a_token_another_caller_stored() {
        let mut manager = AuthorizationManager::new_with_oauth_http_client(
            "https://mcp.example.com/mcp",
            Arc::new(UnreachableTokenEndpoint),
        )
        .await
        .unwrap();
        manager.set_metadata(AuthorizationMetadata {
            authorization_endpoint: "https://auth.example.com/authorize".into(),
            token_endpoint: "https://auth.example.com/token".into(),
            ..Default::default()
        });
        manager.configure_client_id("client").unwrap();

        let mut token_response = OAuthTokenResponse::new(
            AccessToken::new("new-token".into()),
            BasicTokenType::Bearer,
            VendorExtraTokenFields::default(),
        );
        token_response.set_refresh_token(Some(RefreshToken::new("stored-refresh".into())));
        let store = InMemoryCredentialStore::new();
        store
            .save(
                StoredCredentials::new("client".into(), Some(token_response), vec![], None)
                    .with_issuer(Some("https://auth.example.com/token".into())),
            )
            .await
            .unwrap();
        manager.set_credential_store(store);

        let seen: Arc<Mutex<Option<Option<String>>>> = Arc::new(Mutex::new(None));
        let seen_in_call = Arc::clone(&seen);
        let result = AuthClient::new(reqwest::Client::new(), manager)
            .call_reacting_to_challenges(Some("stale-token".into()), move |token| {
                let seen_in_call = Arc::clone(&seen_in_call);
                async move {
                    *seen_in_call.lock().unwrap() = Some(token.clone());
                    if token.as_deref() == Some("new-token") {
                        Ok("retried")
                    } else {
                        Err(StreamableHttpError::AuthRequired(AuthRequiredError::new(
                            "Bearer".into(),
                        )))
                    }
                }
            })
            .await;

        assert_eq!(result.unwrap(), "retried");
        assert_eq!(
            seen.lock().unwrap().clone().flatten().as_deref(),
            Some("new-token"),
            "the retry must use the token the other caller stored, not the rejected one"
        );
    }

    struct FixedTokenEndpoint;

    impl OAuthHttpClient for FixedTokenEndpoint {
        fn execute(&self, _: OAuthHttpRequest) -> OAuthHttpClientFuture<'_> {
            Box::pin(async {
                Ok(oauth2::http::Response::builder()
                    .status(200)
                    .header("content-type", "application/json")
                    .body(br#"{"access_token":"refreshed-token","token_type":"Bearer"}"#.to_vec())
                    .unwrap())
            })
        }
    }

    /// A replacement token the server rejects (revoked before its recorded
    /// expiry) must not be reused forever: the request still refreshes once.
    #[tokio::test]
    async fn reactive_retry_refreshes_a_rejected_replacement_token() {
        let mut manager = AuthorizationManager::new_with_oauth_http_client(
            "https://mcp.example.com/mcp",
            Arc::new(FixedTokenEndpoint),
        )
        .await
        .unwrap();
        manager.set_metadata(AuthorizationMetadata {
            authorization_endpoint: "https://auth.example.com/authorize".into(),
            token_endpoint: "https://auth.example.com/token".into(),
            ..Default::default()
        });
        manager.configure_client_id("client").unwrap();

        let mut token_response = OAuthTokenResponse::new(
            AccessToken::new("revoked-token".into()),
            BasicTokenType::Bearer,
            VendorExtraTokenFields::default(),
        );
        token_response.set_refresh_token(Some(RefreshToken::new("stored-refresh".into())));
        let store = InMemoryCredentialStore::new();
        store
            .save(
                StoredCredentials::new("client".into(), Some(token_response), vec![], None)
                    .with_issuer(Some("https://auth.example.com/token".into())),
            )
            .await
            .unwrap();
        manager.set_credential_store(store);

        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_in_call = Arc::clone(&seen);
        let result = AuthClient::new(reqwest::Client::new(), manager)
            .call_reacting_to_challenges(Some("stale-header-token".into()), move |token| {
                let seen_in_call = Arc::clone(&seen_in_call);
                async move {
                    seen_in_call.lock().unwrap().push(token.clone());
                    if token.as_deref() == Some("refreshed-token") {
                        Ok("recovered")
                    } else {
                        Err(StreamableHttpError::AuthRequired(AuthRequiredError::new(
                            "Bearer".into(),
                        )))
                    }
                }
            })
            .await;

        assert_eq!(result.unwrap(), "recovered");
        assert_eq!(
            seen.lock().unwrap().as_slice(),
            [
                Some("stale-header-token".to_string()),
                Some("revoked-token".to_string()),
                Some("refreshed-token".to_string()),
            ],
            "the rejected replacement must lead to a refresh, not a permanent challenge"
        );
    }
}
