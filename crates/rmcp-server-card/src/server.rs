//! Serving Server Cards and AI Catalogs over HTTP.
//!
//! [`DiscoveryService`] is a tower service, so it mounts on any tower-based
//! router next to rmcp's streamable HTTP service:
//!
//! ```rust,ignore
//! let card = ServerCard::from_implementation("com.example/weather", &server_info)
//!     .with_remote(Remote::streamable_http("https://mcp.example.com/mcp"));
//! let router = axum::Router::new()
//!     .nest_service("/mcp", mcp_service)
//!     .route_service("/mcp/server-card", DiscoveryService::server_card(&card)?)
//!     .route_service(AI_CATALOG_WELL_KNOWN_PATH, DiscoveryService::ai_catalog(&catalog)?);
//! ```

use std::{
    convert::Infallible,
    fmt::Write as _,
    future::{Ready, ready},
    sync::Arc,
    task::{Context, Poll},
    time::Duration,
};

use bytes::Bytes;
use http::{HeaderMap, HeaderValue, Method, Request, Response, StatusCode, header};
use http_body_util::Full;
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::{
    SERVER_CARD_MEDIA_TYPE, ServerCard, ValidationErrors,
    catalog::{AI_CATALOG_MEDIA_TYPE, AiCatalog},
};

const DEFAULT_MAX_AGE: Duration = Duration::from_secs(3600);

/// Serves one discovery document (a Server Card or an AI Catalog) with the
/// headers the discovery spec asks for: its media type, permissive CORS,
/// `Cache-Control`, and a strong `ETag` answered with `304 Not Modified` when
/// a request's `If-None-Match` matches.
///
/// It answers `GET`, `HEAD` and the `OPTIONS` preflight, and `405` otherwise.
/// The document is serialized once, when the service is created.
#[derive(Debug, Clone)]
pub struct DiscoveryService {
    document: Arc<Document>,
}

#[derive(Debug, Clone)]
struct Document {
    body: Bytes,
    media_type: HeaderValue,
    etag: HeaderValue,
    cache_control: HeaderValue,
}

impl DiscoveryService {
    /// Serves `card` after checking it against the v1 rules.
    pub fn server_card(card: &ServerCard) -> Result<Self, ValidationErrors> {
        card.validate()?;
        Ok(Self::serving(card, SERVER_CARD_MEDIA_TYPE))
    }

    /// Serves `catalog` after checking its entries.
    pub fn ai_catalog(catalog: &AiCatalog) -> Result<Self, ValidationErrors> {
        catalog.validate()?;
        Ok(Self::serving(catalog, AI_CATALOG_MEDIA_TYPE))
    }

    fn serving(document: &impl Serialize, media_type: &'static str) -> Self {
        let body = Bytes::from(
            serde_json::to_vec(document).expect("discovery documents serialize to JSON"),
        );
        let mut etag = String::from("\"");
        for byte in Sha256::digest(&body) {
            let _ = write!(etag, "{byte:02x}");
        }
        etag.push('"');
        Self {
            document: Arc::new(Document {
                body,
                media_type: HeaderValue::from_static(media_type),
                etag: HeaderValue::try_from(etag).expect("a hex digest is a valid header value"),
                cache_control: cache_control(DEFAULT_MAX_AGE),
            }),
        }
    }

    /// Replaces the default `max-age` of one hour.
    pub fn with_max_age(mut self, max_age: Duration) -> Self {
        Arc::make_mut(&mut self.document).cache_control = cache_control(max_age);
        self
    }

    /// The serialized document.
    pub fn body(&self) -> &Bytes {
        &self.document.body
    }

    /// Builds the response to a request with this method and these headers.
    pub fn respond(&self, method: &Method, request_headers: &HeaderMap) -> Response<Full<Bytes>> {
        let document = &self.document;
        let mut response = Response::new(Full::default());
        let headers = response.headers_mut();
        headers.insert(
            header::ACCESS_CONTROL_ALLOW_ORIGIN,
            HeaderValue::from_static("*"),
        );
        headers.insert(
            header::ACCESS_CONTROL_EXPOSE_HEADERS,
            HeaderValue::from_static("ETag"),
        );

        if method == Method::OPTIONS {
            *response.status_mut() = StatusCode::NO_CONTENT;
            let headers = response.headers_mut();
            headers.insert(
                header::ACCESS_CONTROL_ALLOW_METHODS,
                HeaderValue::from_static("GET"),
            );
            headers.insert(
                header::ACCESS_CONTROL_ALLOW_HEADERS,
                HeaderValue::from_static("Content-Type, If-None-Match"),
            );
            return response;
        }
        if method != Method::GET && method != Method::HEAD {
            *response.status_mut() = StatusCode::METHOD_NOT_ALLOWED;
            response.headers_mut().insert(
                header::ALLOW,
                HeaderValue::from_static("GET, HEAD, OPTIONS"),
            );
            return response;
        }

        let headers = response.headers_mut();
        headers.insert(header::ETAG, document.etag.clone());
        headers.insert(header::CACHE_CONTROL, document.cache_control.clone());
        if if_none_match(request_headers, &document.etag) {
            *response.status_mut() = StatusCode::NOT_MODIFIED;
            return response;
        }
        headers.insert(header::CONTENT_TYPE, document.media_type.clone());
        headers.insert(
            header::CONTENT_LENGTH,
            HeaderValue::from(document.body.len()),
        );
        if method == Method::GET {
            *response.body_mut() = Full::new(document.body.clone());
        }
        response
    }
}

impl<B> tower_service::Service<Request<B>> for DiscoveryService {
    type Response = Response<Full<Bytes>>;
    type Error = Infallible;
    type Future = Ready<Result<Self::Response, Infallible>>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Infallible>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, request: Request<B>) -> Self::Future {
        ready(Ok(self.respond(request.method(), request.headers())))
    }
}

fn cache_control(max_age: Duration) -> HeaderValue {
    HeaderValue::try_from(format!("public, max-age={}", max_age.as_secs()))
        .expect("a number is a valid header value")
}

/// `If-None-Match` uses weak comparison (RFC 9110 §13.1.2): a `W/` prefix on
/// either tag is ignored, and `*` matches any current representation.
fn if_none_match(headers: &HeaderMap, etag: &HeaderValue) -> bool {
    let current = etag.as_bytes();
    headers
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .map(str::trim)
        .any(|tag| tag == "*" || tag.strip_prefix("W/").unwrap_or(tag).as_bytes() == current)
}
