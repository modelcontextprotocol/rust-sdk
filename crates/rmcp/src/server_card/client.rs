//! HTTP discovery without starting an MCP connection or sending MCP credentials.

use std::{collections::BTreeMap, time::Duration};

use reqwest::{
    StatusCode,
    header::{self, HeaderValue},
};
use url::{Host, Origin, Url};

use super::{
    AI_CATALOG_MEDIA_TYPE, AI_CATALOG_PATH, AiCatalog, CardSource, SERVER_CARD_MEDIA_TYPE,
    ServerCard, ValidationError, validate_http_url,
};
use crate::model::JsonObject;

const MAX_REDIRECTS: usize = 5;
const MAX_DOCUMENT_BYTES: usize = 1024 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum DiscoveryError {
    #[error(transparent)]
    Validation(#[from] ValidationError),
    #[error("discovery URLs must use HTTPS except on loopback")]
    InsecureUrl,
    #[error("invalid discovery redirect: {0}")]
    Redirect(&'static str),
    #[error("unexpected discovery HTTP status {0}")]
    Status(StatusCode),
    #[error("discovery document exceeds {MAX_DOCUMENT_BYTES} bytes")]
    DocumentTooLarge,
    #[error("discovery HTTP request failed: {0}")]
    Http(#[from] reqwest::Error),
    #[error("invalid discovery document: {0}")]
    Json(#[from] serde_json::Error),
    #[error("discovery request timed out")]
    Timeout,
}

/// A fetched representation and its cache metadata. Keep it to revalidate with
/// `If-None-Match` when stale according to the response's `Cache-Control`.
#[derive(Debug, Clone)]
pub struct Fetched<T> {
    document: T,
    request_url: Url,
    final_url: Url,
    crossed_origin: bool,
    etag: Option<HeaderValue>,
    cache_control: Option<HeaderValue>,
}

impl<T> Fetched<T> {
    pub fn document(&self) -> &T {
        &self.document
    }

    pub fn final_url(&self) -> &Url {
        &self.final_url
    }

    pub fn etag(&self) -> Option<&HeaderValue> {
        self.etag.as_ref()
    }

    pub fn cache_control(&self) -> Option<&HeaderValue> {
        self.cache_control.as_ref()
    }
}

/// A card separated from its security-sensitive extension information.
#[derive(Clone)]
pub struct ResolvedServerCard {
    advisory: ServerCard,
    extensions: Vec<Option<BTreeMap<String, JsonObject>>>,
    trusted_host: Option<Origin>,
}

impl std::fmt::Debug for ResolvedServerCard {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ResolvedServerCard")
            .field("advisory", &self.advisory)
            .finish_non_exhaustive()
    }
}

impl ResolvedServerCard {
    pub fn from_inline(card: ServerCard) -> Result<Self, ValidationError> {
        card.validate()?;
        Ok(Self::new(card, None))
    }

    fn new(mut card: ServerCard, trusted_host: Option<Origin>) -> Self {
        let extensions = card
            .remotes
            .iter_mut()
            .flatten()
            .map(|remote| remote.extensions_info.take())
            .collect();
        Self {
            advisory: card,
            extensions,
            trusted_host,
        }
    }

    /// Advisory card fields, with `extensionsInfo` omitted.
    pub fn card(&self) -> &ServerCard {
        &self.advisory
    }

    /// Security-relevant metadata for the chosen remote, only when this card
    /// was fetched over HTTPS from the same origin as the actual remote URL
    /// and never crossed origins during the fetch.
    ///
    /// For URL templates, pass the actual remote URL **after** substituting
    /// variables. Obtain extension support itself from the live connection.
    pub fn trusted_extensions_info(
        &self,
        remote_index: usize,
        resolved_remote_url: &Url,
    ) -> Option<&BTreeMap<String, JsonObject>> {
        validate_http_url(resolved_remote_url).ok()?;
        if self.trusted_host.as_ref()? != &resolved_remote_url.origin() {
            return None;
        }
        let remote = self.advisory.remotes.as_ref()?.get(remote_index)?;
        if !remote.url.contains('{')
            && Url::parse(&remote.url).ok().as_ref() != Some(resolved_remote_url)
        {
            return None;
        }
        self.extensions.get(remote_index)?.as_ref()
    }
}

/// Opt-in public HTTP discovery client. It makes no MCP requests and does not
/// load linked cards until explicitly asked to fetch their URLs.
#[derive(Debug, Clone)]
pub struct DiscoveryClient {
    http: reqwest::Client,
}

impl DiscoveryClient {
    pub fn new() -> Result<Self, DiscoveryError> {
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(REQUEST_TIMEOUT)
            .build()?;
        Ok(Self { http })
    }

    /// Fetch the well-known AI Catalog at the given server's origin.
    ///
    /// Inline cards never retain `extensionsInfo` when fetched through this client.
    pub async fn fetch_catalog(
        &self,
        origin: &Url,
        cached: Option<&Fetched<AiCatalog>>,
    ) -> Result<Fetched<AiCatalog>, DiscoveryError> {
        let mut url = origin.clone();
        url.set_fragment(None);
        validate_http_url(&url)?;
        url.set_query(None);
        url.set_path(AI_CATALOG_PATH);
        self.fetch(url, AI_CATALOG_MEDIA_TYPE, cached, |bytes| {
            let mut catalog: AiCatalog = serde_json::from_slice(bytes)?;
            catalog.validate()?;
            for entry in &mut catalog.entries {
                if let CardSource::Inline(card) = &mut entry.source {
                    for remote in card.remotes.iter_mut().flatten() {
                        remote.extensions_info = None;
                    }
                }
            }
            Ok(catalog)
        })
        .await
    }

    /// Fetch the exact hosted URL advertised by a catalog, not a guessed path.
    /// Cross-origin cards and redirects can supply advisory metadata only.
    pub async fn fetch_card(
        &self,
        url: &Url,
        cached: Option<&Fetched<ResolvedServerCard>>,
    ) -> Result<Fetched<ResolvedServerCard>, DiscoveryError> {
        let mut fetched = self
            .fetch(url.clone(), SERVER_CARD_MEDIA_TYPE, cached, |bytes| {
                let card: ServerCard = serde_json::from_slice(bytes)?;
                card.validate()?;
                Ok(ResolvedServerCard::new(card, None))
            })
            .await?;
        fetched.document.trusted_host = trusted_host(&fetched.final_url, fetched.crossed_origin);
        Ok(fetched)
    }

    async fn fetch<T: Clone>(
        &self,
        request_url: Url,
        media_type: &'static str,
        cached: Option<&Fetched<T>>,
        parse: impl FnOnce(&[u8]) -> Result<T, DiscoveryError>,
    ) -> Result<Fetched<T>, DiscoveryError> {
        tokio::time::timeout(REQUEST_TIMEOUT, async {
            let mut current = request_url.clone();
            let mut crossed_origin = false;
            for redirects in 0..=MAX_REDIRECTS {
                validate_target(&current)?;
                let mut request = self
                    .http
                    .get(current.clone())
                    .header(header::ACCEPT, media_type);
                let revalidate = cached.filter(|entry| {
                    entry.request_url == request_url
                        && entry.final_url == current
                        && entry.etag.is_some()
                });
                if let Some(etag) = revalidate.and_then(|entry| entry.etag.as_ref()) {
                    request = request.header(header::IF_NONE_MATCH, etag);
                }
                let mut response = request.send().await?;
                let status = response.status();
                if matches!(status.as_u16(), 301 | 302 | 303 | 307 | 308) {
                    if redirects == MAX_REDIRECTS {
                        return Err(DiscoveryError::Redirect("too many hops"));
                    }
                    let location = response
                        .headers()
                        .get(header::LOCATION)
                        .and_then(|value| value.to_str().ok())
                        .ok_or(DiscoveryError::Redirect("missing or invalid Location"))?;
                    let mut next = current
                        .join(location)
                        .map_err(|_| DiscoveryError::Redirect("invalid Location URL"))?;
                    next.set_fragment(None);
                    if current.scheme() == "https" && next.scheme() != "https" {
                        return Err(DiscoveryError::Redirect("HTTPS downgrade"));
                    }
                    crossed_origin |= current.origin() != next.origin();
                    current = next;
                    continue;
                }
                let etag = response.headers().get(header::ETAG).cloned();
                let cache_control = response.headers().get(header::CACHE_CONTROL).cloned();
                if status == StatusCode::NOT_MODIFIED {
                    let mut entry = revalidate.cloned().ok_or(DiscoveryError::Status(status))?;
                    entry.etag = etag.or(entry.etag);
                    entry.cache_control = cache_control.or(entry.cache_control);
                    entry.crossed_origin |= crossed_origin;
                    return Ok(entry);
                }
                if status != StatusCode::OK {
                    return Err(DiscoveryError::Status(status));
                }
                let mut bytes = Vec::new();
                while let Some(chunk) = response.chunk().await? {
                    if bytes.len() + chunk.len() > MAX_DOCUMENT_BYTES {
                        return Err(DiscoveryError::DocumentTooLarge);
                    }
                    bytes.extend_from_slice(&chunk);
                }
                let document = parse(&bytes)?;
                return Ok(Fetched {
                    document,
                    request_url,
                    final_url: current,
                    crossed_origin,
                    etag,
                    cache_control,
                });
            }
            unreachable!("the final redirect returns an error")
        })
        .await
        .map_err(|_| DiscoveryError::Timeout)?
    }
}

fn validate_target(url: &Url) -> Result<(), DiscoveryError> {
    validate_http_url(url)?;
    if url.scheme() == "https" {
        return Ok(());
    }
    match url.host() {
        Some(Host::Ipv4(addr)) if addr.is_loopback() => Ok(()),
        Some(Host::Ipv6(addr)) if addr.is_loopback() => Ok(()),
        Some(Host::Domain("localhost")) => Ok(()),
        _ => Err(DiscoveryError::InsecureUrl),
    }
}

fn trusted_host(url: &Url, crossed_origin: bool) -> Option<Origin> {
    (url.scheme() == "https" && !crossed_origin).then(|| url.origin())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn card() -> ServerCard {
        serde_json::from_value(json!({
            "$schema": super::super::SERVER_CARD_SCHEMA,
            "name": "com.example/weather",
            "version": "1.0.0",
            "description": "Weather forecasts",
            "remotes": [
                {"type": "streamable-http", "url": "https://example.com:443/mcp",
                 "extensionsInfo": {"com.example/events": {"key": "public"}}},
                {"type": "streamable-http", "url": "{base}/mcp",
                 "extensionsInfo": {"com.example/events": {"key": "templated"}}}
            ]
        }))
        .unwrap()
    }

    #[test]
    fn only_direct_or_same_origin_https_yields_trusted_metadata() {
        let hosted = Url::parse("https://example.com/card").unwrap();
        let same = Url::parse("https://example.com/mcp").unwrap();
        let different_port = Url::parse("https://example.com:8443/mcp").unwrap();
        let different_host = Url::parse("https://elsewhere.example/mcp").unwrap();
        let http = Url::parse("http://example.com/mcp").unwrap();
        let different_path = Url::parse("https://example.com/other").unwrap();
        let trusted = ResolvedServerCard::new(card(), trusted_host(&hosted, false));
        assert!(trusted.trusted_extensions_info(0, &same).is_some());
        assert!(trusted.trusted_extensions_info(1, &same).is_some());
        assert!(
            trusted
                .trusted_extensions_info(0, &different_path)
                .is_none()
        );
        for url in [&different_port, &different_host, &http] {
            assert!(trusted.trusted_extensions_info(1, url).is_none());
        }
        for card in [
            ResolvedServerCard::new(card(), trusted_host(&hosted, true)),
            ResolvedServerCard::new(card(), trusted_host(&http, false)),
            ResolvedServerCard::from_inline(card()).unwrap(),
        ] {
            assert!(card.trusted_extensions_info(0, &same).is_none());
            assert!(
                card.card().remotes.as_ref().unwrap()[0]
                    .extensions_info
                    .is_none()
            );
        }
    }

    #[cfg(feature = "server-card-server")]
    #[tokio::test]
    async fn fetches_catalog_and_card_and_revalidates_the_final_url() {
        use axum::{Router, response::Redirect, routing::get};

        use super::super::{CatalogEntry, server::DiscoveryDocument};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = Url::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
        let redirect_url = origin.join("/redirect").unwrap();
        let hosted = CatalogEntry::new("hosted", CardSource::Hosted(redirect_url.clone())).unwrap();
        let inline = CatalogEntry::new("inline", CardSource::Inline(Box::new(card()))).unwrap();
        let catalog = AiCatalog::new(vec![hosted, inline]);
        let card = DiscoveryDocument::card(&card()).unwrap();
        let app = Router::new()
            .route_service(
                AI_CATALOG_PATH,
                DiscoveryDocument::catalog(&catalog).unwrap(),
            )
            .route("/redirect", get(|| async { Redirect::temporary("/card") }))
            .route(
                "/card",
                get(move |headers: axum::http::HeaderMap| {
                    let mut card = card.clone();
                    async move {
                        use tower_service::Service;
                        assert_eq!(headers[header::ACCEPT], SERVER_CARD_MEDIA_TYPE);
                        let mut request = axum::http::Request::new(());
                        *request.headers_mut() = headers;
                        let mut response = card.call(request).await.unwrap();
                        if response.status() == StatusCode::NOT_MODIFIED {
                            response.headers_mut().insert(
                                header::CACHE_CONTROL,
                                HeaderValue::from_static("public, max-age=60"),
                            );
                        }
                        response
                    }
                }),
            );
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let client = DiscoveryClient::new().unwrap();
        let fetched = client.fetch_catalog(&origin, None).await.unwrap();
        let CardSource::Inline(inline) = &fetched.document().entries[1].source else {
            panic!("expected an inline card");
        };
        assert!(
            inline.remotes.as_ref().unwrap()[0]
                .extensions_info
                .is_none()
        );
        let first = client.fetch_card(&redirect_url, None).await.unwrap();
        assert_eq!(first.final_url(), &origin.join("/card").unwrap());
        let revalidated = client
            .fetch_card(&redirect_url, Some(&first))
            .await
            .unwrap();
        assert_eq!(revalidated.etag(), first.etag());
        assert_eq!(revalidated.cache_control().unwrap(), "public, max-age=60");
        assert_eq!(revalidated.document().card(), first.document().card());
        assert!(
            revalidated
                .document()
                .trusted_extensions_info(0, &origin.join("/mcp").unwrap())
                .is_none()
        );
        task.abort();
    }
}
