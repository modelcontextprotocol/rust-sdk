//! Experimental HTTP discovery without starting an MCP connection.
//!
//! Enable `server-card-client` and a TLS feature such as `reqwest` for HTTPS.

use std::collections::BTreeMap;

use reqwest::{
    StatusCode,
    header::{self, HeaderValue},
};
use serde::de::DeserializeOwned;
use url::{Host, Origin, Url};

use super::{
    AI_CATALOG_MEDIA_TYPE, AI_CATALOG_PATH, AiCatalog, CardSource, SERVER_CARD_MEDIA_TYPE,
    ServerCard, ValidationError, validate_http_url,
};
use crate::model::JsonObject;

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum DiscoveryError {
    #[error("discovery URLs must use HTTPS except on loopback")]
    InsecureUrl,
    #[error("unexpected discovery HTTP status {0}")]
    Status(StatusCode),
    #[error("discovery HTTP request failed: {0}")]
    Http(#[from] reqwest::Error),
    #[error("invalid discovery JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Validation(#[from] ValidationError),
}

/// Metadata for a caller-managed cache. The client does not store responses.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct CacheHeaders {
    pub etag: Option<HeaderValue>,
    pub cache_control: Option<HeaderValue>,
}

#[derive(Debug)]
#[non_exhaustive]
pub enum FetchResult<T> {
    Modified {
        document: T,
        cache: CacheHeaders,
    },
    /// Keep the previously fetched document, including its original provenance.
    NotModified {
        cache: CacheHeaders,
    },
}

impl<T> FetchResult<T> {
    fn try_map<U>(
        self,
        map: impl FnOnce(T) -> Result<U, DiscoveryError>,
    ) -> Result<FetchResult<U>, DiscoveryError> {
        Ok(match self {
            Self::Modified { document, cache } => FetchResult::Modified {
                document: map(document)?,
                cache,
            },
            Self::NotModified { cache } => FetchResult::NotModified { cache },
        })
    }
}

/// A card with the provenance needed to evaluate `extensionsInfo`.
#[derive(Debug, Clone)]
pub struct DiscoveredCard {
    card: ServerCard,
    trusted_origin: Option<Origin>,
}

impl DiscoveredCard {
    /// The card's claims are advisory. Verify capabilities on the live connection.
    pub fn card(&self) -> &ServerCard {
        &self.card
    }

    /// Return `extensionsInfo` only when the card was fetched without redirects
    /// over HTTPS from the same origin as this remote.
    ///
    /// Pass the actual connection URL for `remote_index`, after substituting any
    /// variables in that remote's URL template.
    pub fn trusted_extensions_info(
        &self,
        remote_index: usize,
        remote_url: &Url,
    ) -> Option<&BTreeMap<String, JsonObject>> {
        validate_http_url(remote_url).ok()?;
        if self.trusted_origin.as_ref()? != &remote_url.origin() {
            return None;
        }
        let remote = self.card.remotes.as_ref()?.get(remote_index)?;
        if !remote.url.contains('{') && Url::parse(&remote.url).ok().as_ref() != Some(remote_url) {
            return None;
        }
        remote.extensions_info.as_ref()
    }
}

#[derive(Debug)]
#[non_exhaustive]
pub struct DiscoveryEntry {
    pub identifier: String,
    pub result: Result<DiscoveredCard, DiscoveryError>,
}

/// Fetches public Server Cards and AI Catalogs. It does not send MCP credentials.
#[derive(Debug, Clone)]
pub struct DiscoveryClient {
    http: reqwest::Client,
    redirects_disabled: bool,
}

impl DiscoveryClient {
    /// Build a client which never follows redirects.
    pub fn new() -> Result<Self, DiscoveryError> {
        Ok(Self::with_client(
            reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .build()?,
            true,
        ))
    }

    /// Use a caller-configured client, including its default headers and policies.
    ///
    /// Set `redirects_disabled` to `true` only if the client is configured never
    /// to follow redirects. Otherwise all cards are advisory: `reqwest` does not
    /// expose intermediate hops, even if the response URL matches the request URL.
    pub fn with_client(http: reqwest::Client, redirects_disabled: bool) -> Self {
        Self {
            http,
            redirects_disabled,
        }
    }

    /// Fetch a card at an exact URL, optionally sending `If-None-Match`.
    /// Use [`super::server_card_url`] to derive the URL from an MCP endpoint.
    pub async fn fetch_card(
        &self,
        url: &Url,
        etag: Option<&HeaderValue>,
    ) -> Result<FetchResult<DiscoveredCard>, DiscoveryError> {
        let (result, unchanged_url) = self.fetch(url, SERVER_CARD_MEDIA_TYPE, etag).await?;
        result.try_map(|card: ServerCard| {
            card.validate()?;
            Ok(DiscoveredCard {
                card,
                trusted_origin: (self.redirects_disabled
                    && unchanged_url
                    && url.scheme() == "https")
                    .then(|| url.origin()),
            })
        })
    }

    /// Fetch the well-known AI Catalog at the given URL's origin.
    pub async fn fetch_well_known_catalog(
        &self,
        origin: &Url,
        etag: Option<&HeaderValue>,
    ) -> Result<FetchResult<AiCatalog>, DiscoveryError> {
        validate_http_url(origin)?;
        let mut url = origin.clone();
        url.set_path(AI_CATALOG_PATH);
        url.set_query(None);
        self.fetch_catalog(&url, etag).await
    }

    /// Fetch an AI Catalog at an exact URL, optionally sending `If-None-Match`.
    pub async fn fetch_catalog(
        &self,
        url: &Url,
        etag: Option<&HeaderValue>,
    ) -> Result<FetchResult<AiCatalog>, DiscoveryError> {
        let (result, _) = self.fetch(url, AI_CATALOG_MEDIA_TYPE, etag).await?;
        result.try_map(|catalog: AiCatalog| {
            catalog.validate()?;
            Ok(catalog)
        })
    }

    /// Resolve the catalog's Server Card entries in order. A failed fetch does
    /// not stop discovery. Inline cards are always advisory.
    pub async fn discover_server_cards(&self, catalog: &AiCatalog) -> Vec<DiscoveryEntry> {
        let mut entries = Vec::with_capacity(catalog.entries.len());
        for entry in &catalog.entries {
            let result = match &entry.source {
                CardSource::Hosted(url) => {
                    self.fetch_card(url, None)
                        .await
                        .and_then(|result| match result {
                            FetchResult::Modified { document, .. } => Ok(document),
                            FetchResult::NotModified { .. } => {
                                Err(DiscoveryError::Status(StatusCode::NOT_MODIFIED))
                            }
                        })
                }
                CardSource::Inline(card) => card
                    .validate()
                    .map(|()| DiscoveredCard {
                        card: card.as_ref().clone(),
                        trusted_origin: None,
                    })
                    .map_err(DiscoveryError::from),
            };
            entries.push(DiscoveryEntry {
                identifier: entry.identifier.clone(),
                result,
            });
        }
        entries
    }

    async fn fetch<T: DeserializeOwned>(
        &self,
        url: &Url,
        accept: &'static str,
        etag: Option<&HeaderValue>,
    ) -> Result<(FetchResult<T>, bool), DiscoveryError> {
        validate_http_url(url)?;
        if url.scheme() != "https" && !is_loopback(url) {
            return Err(DiscoveryError::InsecureUrl);
        }
        let mut request = self.http.get(url.clone()).header(header::ACCEPT, accept);
        if let Some(etag) = etag {
            request = request.header(header::IF_NONE_MATCH, etag);
        }
        let response = request.send().await?;
        let status = response.status();
        let unchanged_url = response.url() == url;
        let cache = CacheHeaders {
            etag: response.headers().get(header::ETAG).cloned(),
            cache_control: response.headers().get(header::CACHE_CONTROL).cloned(),
        };
        if status == StatusCode::NOT_MODIFIED && etag.is_some() && unchanged_url {
            return Ok((FetchResult::NotModified { cache }, unchanged_url));
        }
        if !status.is_success() {
            return Err(DiscoveryError::Status(status));
        }
        let document = serde_json::from_slice(&response.bytes().await?)?;
        Ok((FetchResult::Modified { document, cache }, unchanged_url))
    }
}

fn is_loopback(url: &Url) -> bool {
    match url.host() {
        Some(Host::Domain("localhost")) => true,
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use axum::{Router, http::HeaderMap, response::Redirect, routing::get};
    use serde_json::{Value, json};
    use tokio::net::TcpListener;

    use super::*;
    use crate::server_card::SERVER_CARD_SCHEMA;

    fn card() -> Value {
        json!({
            "$schema": SERVER_CARD_SCHEMA,
            "name": "com.example/weather",
            "version": "1.0.0",
            "description": "Weather forecasts",
            "remotes": [
                {"type": "streamable-http", "url": "https://example.com/mcp",
                 "extensionsInfo": {"com.example/events": {}}},
                {"type": "streamable-http", "url": "{base}/mcp",
                 "extensionsInfo": {"com.example/events": {}}}
            ]
        })
    }

    #[test]
    fn compares_each_remote_against_the_cards_origin() {
        let url = |value| Url::parse(value).unwrap();
        let card = DiscoveredCard {
            card: serde_json::from_value(card()).unwrap(),
            trusted_origin: Some(url("https://example.com/card").origin()),
        };
        let same = url("https://example.com:443/mcp");
        assert!(card.trusted_extensions_info(0, &same).is_some());
        assert!(card.trusted_extensions_info(1, &same).is_some());
        assert!(
            card.trusted_extensions_info(0, &url("https://example.com/other"))
                .is_none()
        );
        for remote in [
            "http://example.com/mcp",
            "https://example.com:8443/mcp",
            "https://different.example/mcp",
        ] {
            assert!(card.trusted_extensions_info(1, &url(remote)).is_none());
        }
    }

    #[tokio::test]
    async fn fetches_and_discovers_without_following_redirects() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = Url::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
        let card_url = origin.join("/card").unwrap();
        let catalog = json!({
            "specVersion": "1.0",
            "entries": [
                {"type": SERVER_CARD_MEDIA_TYPE, "identifier": "missing",
                 "url": origin.join("/missing").unwrap()},
                {"type": SERVER_CARD_MEDIA_TYPE, "identifier": "hosted", "url": card_url},
                {"type": "application/other"},
                {"type": SERVER_CARD_MEDIA_TYPE, "identifier": "inline", "data": card()}
            ]
        });
        let app = Router::new()
            .route(
                AI_CATALOG_PATH,
                get(move |headers: HeaderMap| async move {
                    assert_eq!(headers[header::ACCEPT], AI_CATALOG_MEDIA_TYPE);
                    catalog.to_string()
                }),
            )
            .route(
                "/card",
                get(|headers: HeaderMap| async move {
                    assert_eq!(headers[header::ACCEPT], SERVER_CARD_MEDIA_TYPE);
                    let status = if let Some(etag) = headers.get(header::IF_NONE_MATCH) {
                        assert_eq!(etag, "\"v1\"");
                        StatusCode::NOT_MODIFIED
                    } else {
                        StatusCode::OK
                    };
                    (status, [(header::ETAG, "\"v1\"")], card().to_string())
                }),
            )
            .route("/redirect", get(|| async { Redirect::temporary("/card") }))
            .route("/unsolicited", get(|| async { StatusCode::NOT_MODIFIED }))
            .route("/invalid", get(|| async { "{}" }));
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let client = DiscoveryClient::new().unwrap();
        let FetchResult::Modified { cache, .. } = client.fetch_card(&card_url, None).await.unwrap()
        else {
            panic!("expected a fresh card");
        };
        assert_eq!(cache.etag.as_ref().unwrap(), "\"v1\"");
        assert!(matches!(
            client.fetch_card(&card_url, cache.etag.as_ref()).await,
            Ok(FetchResult::NotModified { .. })
        ));
        for (path, expected) in [
            ("/redirect", StatusCode::TEMPORARY_REDIRECT),
            ("/unsolicited", StatusCode::NOT_MODIFIED),
        ] {
            assert!(matches!(
                client.fetch_card(&origin.join(path).unwrap(), None).await,
                Err(DiscoveryError::Status(status)) if status == expected
            ));
        }
        assert!(matches!(
            client
                .fetch_card(&origin.join("/invalid").unwrap(), None)
                .await,
            Err(DiscoveryError::Json(_))
        ));
        assert!(matches!(
            client
                .fetch_card(&Url::parse("http://example.com/card").unwrap(), None)
                .await,
            Err(DiscoveryError::InsecureUrl)
        ));

        let FetchResult::Modified { document, .. } = client
            .fetch_well_known_catalog(&origin.join("/different?query").unwrap(), None)
            .await
            .unwrap()
        else {
            panic!("expected a fresh catalog");
        };
        let entries = client.discover_server_cards(&document).await;
        assert_eq!(
            entries
                .iter()
                .map(|entry| entry.identifier.as_str())
                .collect::<Vec<_>>(),
            ["missing", "hosted", "inline"]
        );
        assert!(matches!(
            entries[0].result,
            Err(DiscoveryError::Status(StatusCode::NOT_FOUND))
        ));
        for entry in &entries[1..] {
            let card = entry.result.as_ref().unwrap();
            assert_eq!(card.card().name, "com.example/weather");
            assert!(
                card.trusted_extensions_info(0, &Url::parse("https://example.com/mcp").unwrap())
                    .is_none()
            );
        }
        server.abort();
    }
}
