//! Public, read-only HTTP services to mount alongside Streamable HTTP.
//!
//! Advertise the exact hosted card URL in the catalog and serve both documents
//! over HTTPS in production. These services handle CORS and conditional GET
//! independently of the MCP endpoint's origin policy.
//!
//! ```rust,ignore
//! use rmcp::server_card::{AI_CATALOG_PATH, server::DiscoveryDocument};
//!
//! let app = axum::Router::new()
//!     .route_service("/mcp", mcp_service)
//!     .route_service("/mcp/server-card", DiscoveryDocument::card(&card)?)
//!     .route_service(AI_CATALOG_PATH, DiscoveryDocument::catalog(&catalog)?);
//! ```

use std::{
    convert::Infallible,
    fmt::Write,
    future::{Ready, ready},
    task::{Context, Poll},
};

use bytes::Bytes;
use http::{HeaderValue, Method, Request, Response, StatusCode, header};
use http_body_util::Full;
use sha2::{Digest, Sha256};
use tower_service::Service;

use super::{
    AI_CATALOG_MEDIA_TYPE, AiCatalog, SERVER_CARD_MEDIA_TYPE, ServerCard, ValidationError,
};

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum DocumentError {
    #[error(transparent)]
    Validation(#[from] ValidationError),
    #[error("could not serialize discovery document: {0}")]
    Json(#[from] serde_json::Error),
}

/// Mount the catalog at [`super::AI_CATALOG_PATH`] and the card at the URL
/// advertised in that catalog, typically `<streamable-http-url>/server-card`.
///
/// Route these services separately from the live MCP handler and its origin
/// validation policy; their documents are public and browser-accessible.
#[derive(Debug, Clone)]
pub struct DiscoveryDocument {
    body: Bytes,
    media_type: &'static str,
    etag: HeaderValue,
}

impl DiscoveryDocument {
    pub fn catalog(catalog: &AiCatalog) -> Result<Self, DocumentError> {
        catalog.validate()?;
        Self::new(catalog, AI_CATALOG_MEDIA_TYPE)
    }

    pub fn card(card: &ServerCard) -> Result<Self, DocumentError> {
        card.validate()?;
        Self::new(card, SERVER_CARD_MEDIA_TYPE)
    }

    fn new(
        document: &impl serde::Serialize,
        media_type: &'static str,
    ) -> Result<Self, DocumentError> {
        let body = Bytes::from(serde_json::to_vec(document)?);
        let mut tag = String::with_capacity(66);
        tag.push('"');
        for byte in Sha256::digest(&body) {
            write!(tag, "{byte:02x}").expect("writing to a String cannot fail");
        }
        tag.push('"');
        let etag = tag
            .parse()
            .expect("quoted hex is a valid HTTP header value");
        Ok(Self {
            body,
            media_type,
            etag,
        })
    }

    fn response<B>(&self, request: &Request<B>) -> Response<Full<Bytes>> {
        let mut response = Response::new(Full::default());
        let headers = response.headers_mut();
        headers.insert(
            header::ACCESS_CONTROL_ALLOW_ORIGIN,
            HeaderValue::from_static("*"),
        );
        headers.insert(
            header::ACCESS_CONTROL_ALLOW_METHODS,
            HeaderValue::from_static("GET"),
        );
        headers.insert(
            header::ACCESS_CONTROL_ALLOW_HEADERS,
            HeaderValue::from_static("Content-Type, If-None-Match"),
        );
        headers.insert(
            header::ACCESS_CONTROL_EXPOSE_HEADERS,
            HeaderValue::from_static("ETag"),
        );
        match *request.method() {
            Method::OPTIONS => *response.status_mut() = StatusCode::NO_CONTENT,
            Method::GET | Method::HEAD => {
                headers.insert(
                    header::CACHE_CONTROL,
                    HeaderValue::from_static("public, max-age=3600"),
                );
                headers.insert(header::ETAG, self.etag.clone());
                if request
                    .headers()
                    .get_all(header::IF_NONE_MATCH)
                    .iter()
                    .any(|value| if_none_match(value.as_bytes(), self.etag.as_bytes()))
                {
                    *response.status_mut() = StatusCode::NOT_MODIFIED;
                } else {
                    response.headers_mut().insert(
                        header::CONTENT_TYPE,
                        HeaderValue::from_static(self.media_type),
                    );
                    response
                        .headers_mut()
                        .insert(header::CONTENT_LENGTH, self.body.len().into());
                    if request.method() == Method::GET {
                        *response.body_mut() = Full::new(self.body.clone());
                    }
                }
            }
            _ => {
                headers.insert(
                    header::ALLOW,
                    HeaderValue::from_static("GET, HEAD, OPTIONS"),
                );
                *response.status_mut() = StatusCode::METHOD_NOT_ALLOWED;
            }
        }
        response
    }
}

fn if_none_match(value: &[u8], etag: &[u8]) -> bool {
    if value.trim_ascii() == b"*" {
        return true;
    }
    let mut quoted = false;
    value
        .split(|b| {
            if *b == b'"' {
                quoted = !quoted;
            }
            *b == b',' && !quoted
        })
        .any(|tag| {
            let tag = tag.trim_ascii();
            tag.strip_prefix(b"W/").unwrap_or(tag) == etag
        })
}

impl<B> Service<Request<B>> for DiscoveryDocument {
    type Response = Response<Full<Bytes>>;
    type Error = Infallible;
    type Future = Ready<Result<Self::Response, Self::Error>>;

    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, request: Request<B>) -> Self::Future {
        ready(Ok(self.response(&request)))
    }
}

#[cfg(test)]
mod tests {
    use http_body_util::BodyExt;

    use super::*;

    #[tokio::test]
    async fn card_validators_cover_weak_lists_and_changed_bytes() {
        let card = ServerCard::new("com.example/weather", "1.0.0", "Weather").unwrap();
        let document = DiscoveryDocument::card(&card).unwrap();
        let response = document.response(&Request::new(()));
        assert_eq!(
            response.headers()[header::CONTENT_TYPE],
            SERVER_CARD_MEDIA_TYPE
        );
        let etag = response.headers()[header::ETAG].clone();
        assert!(
            !response
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .is_empty()
        );

        let request = Request::builder()
            .header(
                header::IF_NONE_MATCH,
                format!("\"other,tag\", W/{}", etag.to_str().unwrap()),
            )
            .body(())
            .unwrap();
        let response = document.response(&request);
        assert_eq!(response.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(response.headers()[header::ETAG], etag);
        assert_eq!(response.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN], "*");
        assert!(
            response
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .is_empty()
        );

        let changed = ServerCard::new("com.example/weather", "1.0.1", "Weather").unwrap();
        let response = DiscoveryDocument::card(&changed)
            .unwrap()
            .response(&request);
        assert_eq!(response.status(), StatusCode::OK);
        assert_ne!(response.headers()[header::ETAG], etag);
    }

    #[test]
    fn catalog_is_read_only() {
        let document = DiscoveryDocument::catalog(&AiCatalog::new(vec![])).unwrap();
        let preflight = Request::builder().method(Method::OPTIONS).body(()).unwrap();
        let response = document.response(&preflight);
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        assert_eq!(
            response.headers()[header::ACCESS_CONTROL_ALLOW_HEADERS],
            "Content-Type, If-None-Match"
        );
        let post = Request::builder().method(Method::POST).body(()).unwrap();
        assert_eq!(
            document.response(&post).status(),
            StatusCode::METHOD_NOT_ALLOWED
        );
    }
}
