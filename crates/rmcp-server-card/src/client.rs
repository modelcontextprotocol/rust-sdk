//! Fetching Server Cards and discovering them through AI Catalogs.
//!
//! Catalog and card URLs come from documents someone else controls, so
//! [`DiscoveryClient`] treats every request as untrusted:
//!
//! - only HTTPS, except plain HTTP to `localhost` and loopback addresses;
//! - private network ranges only after
//!   [`DiscoveryClientBuilder::allow_private_networks`], and link-local or
//!   reserved ranges (such as cloud instance metadata) never, checked on the
//!   addresses each name resolves to;
//! - redirects only within the requested origin;
//! - a size limit on every response, and a timeout.
//!
//! HTTPS needs a TLS backend: enable this crate's `rustls` or `native-tls`
//! feature, or the matching `reqwest` feature yourself.

mod address_policy;

use std::{collections::BTreeMap, sync::Arc, time::Duration};

use bytes::Bytes;
use reqwest::{StatusCode, header};
use serde_json::{Map, Value};
use url::Url;

use self::address_policy::{AddressPolicy, is_loopback_url};
use crate::{
    ResolvedRemote, SERVER_CARD_MEDIA_TYPE, ServerCard, ServerCardError, ValidationErrors,
    catalog::{AI_CATALOG_MEDIA_TYPE, AI_CATALOG_WELL_KNOWN_PATH, AiCatalog},
};

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_MAX_BODY_BYTES: usize = 1024 * 1024;
const DEFAULT_MAX_CARDS: usize = 32;
const MAX_REDIRECTS: usize = 5;

/// A discovery request failed or returned an unusable document.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum DiscoveryError {
    /// The URL could not be parsed or is not `http` or `https`.
    #[error("`{0}` is not an absolute http(s) URL")]
    InvalidUrl(String),
    /// Plain HTTP to a host other than this machine.
    #[error("`{0}` must use https")]
    InsecureUrl(Url),
    /// The URL names an address discovery may not reach.
    #[error("`{0}` names an address discovery may not reach")]
    DisallowedAddress(Url),
    /// The server redirected to another origin, which is not followed.
    #[error("`{0}` redirected to another origin")]
    CrossOriginRedirect(Url),
    /// The response status was not a success.
    #[error("`{url}` answered {status}")]
    Status {
        /// The requested URL.
        url: Url,
        /// The response status.
        status: StatusCode,
    },
    /// The response exceeded the size limit.
    #[error("`{url}` returned more than {limit} bytes")]
    TooLarge {
        /// The requested URL.
        url: Url,
        /// The configured limit.
        limit: usize,
    },
    /// The catalog lists more Server Cards than the client fetches.
    #[error("the catalog lists more than {0} Server Cards")]
    TooManyCards(usize),
    /// The document is not JSON of the expected shape.
    #[error("`{url}` is not a valid document: {source}")]
    Malformed {
        /// Where the document came from.
        url: Url,
        /// The parse error.
        source: serde_json::Error,
    },
    /// The document parsed but breaks a v1 rule.
    #[error("`{url}` breaks the spec: {errors}")]
    Invalid {
        /// Where the document came from.
        url: Url,
        /// The violations.
        errors: ValidationErrors,
    },
    /// The request could not be completed.
    #[error(transparent)]
    Request(#[from] reqwest::Error),
}

impl DiscoveryError {
    fn from_card(url: Url, error: ServerCardError) -> Self {
        match error {
            ServerCardError::Malformed(source) => Self::Malformed { url, source },
            ServerCardError::Invalid(errors) => Self::Invalid { url, errors },
        }
    }
}

/// Where a Server Card was read from.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum CardSource {
    /// Fetched from this URL.
    Hosted(Url),
    /// Embedded in the catalog at this URL.
    Inline(Url),
}

/// A Server Card and where it came from.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct FetchedServerCard {
    /// The validated card.
    pub card: ServerCard,
    /// Where it was read from.
    pub source: CardSource,
}

impl FetchedServerCard {
    /// Returns the `extensionsInfo` of `remote` only when the spec allows
    /// relying on it for a security decision, such as trusting a webhook
    /// signing key: the card was fetched over HTTPS from the same origin as
    /// the remote's resolved URL. This client never follows a redirect to
    /// another origin, so the fetched URL's origin is the one that served it.
    /// Inline catalog cards never qualify.
    pub fn trusted_extensions_info<'a>(
        &self,
        remote: &'a ResolvedRemote,
    ) -> Option<&'a BTreeMap<String, Map<String, Value>>> {
        match &self.source {
            CardSource::Hosted(url)
                if url.scheme() == "https" && url.origin() == remote.url.origin() =>
            {
                Some(&remote.extensions_info)
            }
            _ => None,
        }
    }
}

/// The outcome for one Server Card entry of a catalog.
#[derive(Debug)]
#[non_exhaustive]
pub struct DiscoveredEntry {
    /// The entry's identifier.
    pub identifier: String,
    /// The card, or why it could not be used.
    pub card: Result<FetchedServerCard, DiscoveryError>,
}

/// The Server Cards a host advertises.
#[derive(Debug)]
#[non_exhaustive]
pub struct Discovery {
    /// Where the catalog was fetched from.
    pub catalog_url: Url,
    /// The catalog, including entries for other artifact types.
    pub catalog: AiCatalog,
    /// One outcome per Server Card entry, in catalog order. A bad entry does
    /// not stop discovery of the others.
    pub entries: Vec<DiscoveredEntry>,
}

/// Returns where the AI Catalog of `url`'s host lives. Any URL on the host
/// works, such as its MCP endpoint; the catalog is always at the root.
pub fn well_known_ai_catalog_url(url: &str) -> Result<Url, DiscoveryError> {
    let url = parse_http_url(url)?;
    url.join(AI_CATALOG_WELL_KNOWN_PATH)
        .map_err(|_| DiscoveryError::InvalidUrl(url.to_string()))
}

fn parse_http_url(url: &str) -> Result<Url, DiscoveryError> {
    Url::parse(url)
        .ok()
        .filter(|parsed| matches!(parsed.scheme(), "http" | "https") && parsed.has_host())
        .ok_or_else(|| DiscoveryError::InvalidUrl(url.to_owned()))
}

/// Outbound request target after the discovery URL policy is applied.
#[derive(Clone, Debug)]
struct FetchRequestUrl(Url);

impl FetchRequestUrl {
    fn from_policy_url(url: Url, policy: &AddressPolicy) -> Result<Self, DiscoveryError> {
        if !matches!(url.scheme(), "http" | "https") {
            return Err(DiscoveryError::InvalidUrl(url.to_string()));
        }
        if url.scheme() == "http" && !is_loopback_url(&url) {
            return Err(DiscoveryError::InsecureUrl(url));
        }
        if !policy.allows_url(&url) {
            return Err(DiscoveryError::DisallowedAddress(url));
        }
        Ok(Self(url))
    }

    fn as_url(&self) -> &Url {
        &self.0
    }

    fn into_url(self) -> Url {
        self.0
    }
}

/// Configures a [`DiscoveryClient`].
#[derive(Debug)]
pub struct DiscoveryClientBuilder {
    http: reqwest::ClientBuilder,
    allow_private_networks: bool,
    max_body_bytes: usize,
    max_cards: usize,
}

impl Default for DiscoveryClientBuilder {
    fn default() -> Self {
        Self::from_reqwest(reqwest::Client::builder().timeout(DEFAULT_TIMEOUT))
    }
}

impl DiscoveryClientBuilder {
    /// Starts from your own reqwest configuration, for example to set proxies,
    /// TLS roots or a timeout. Its DNS resolver and redirect policy are
    /// replaced by the discovery policy.
    pub fn from_reqwest(http: reqwest::ClientBuilder) -> Self {
        Self {
            http,
            allow_private_networks: false,
            max_body_bytes: DEFAULT_MAX_BODY_BYTES,
            max_cards: DEFAULT_MAX_CARDS,
        }
    }

    /// Allows hosts on private networks (RFC 1918, CGNAT, IPv6 unique local),
    /// for intranet deployments. Off by default.
    pub fn allow_private_networks(mut self, allow: bool) -> Self {
        self.allow_private_networks = allow;
        self
    }

    /// Caps each response body; 1 MiB by default.
    pub fn max_body_bytes(mut self, limit: usize) -> Self {
        self.max_body_bytes = limit;
        self
    }

    /// Caps how many Server Cards one discovery fetches; 32 by default.
    pub fn max_cards(mut self, limit: usize) -> Self {
        self.max_cards = limit;
        self
    }

    /// Builds the client.
    pub fn build(self) -> Result<DiscoveryClient, DiscoveryError> {
        let policy = AddressPolicy::new(self.allow_private_networks);
        let http = self
            .http
            .dns_resolver(Arc::new(policy.clone()))
            .redirect(same_origin_redirects())
            .build()?;
        Ok(DiscoveryClient {
            http,
            policy,
            max_body_bytes: self.max_body_bytes,
            max_cards: self.max_cards,
        })
    }
}

fn same_origin_redirects() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        let same_origin = attempt
            .previous()
            .first()
            .is_some_and(|original| original.origin() == attempt.url().origin());
        if !same_origin {
            attempt.stop()
        } else if attempt.previous().len() > MAX_REDIRECTS {
            attempt.error(format!("exceeded {MAX_REDIRECTS} redirects"))
        } else {
            attempt.follow()
        }
    })
}

/// Fetches Server Cards and AI Catalogs under the discovery policy described
/// in the [module documentation](self).
#[derive(Debug, Clone)]
pub struct DiscoveryClient {
    http: reqwest::Client,
    policy: AddressPolicy,
    max_body_bytes: usize,
    max_cards: usize,
}

impl DiscoveryClient {
    /// A client with the default policy.
    pub fn new() -> Result<Self, DiscoveryError> {
        Self::builder().build()
    }

    /// Configures a client.
    pub fn builder() -> DiscoveryClientBuilder {
        DiscoveryClientBuilder::default()
    }

    /// Fetches and validates the Server Card at `url`.
    pub async fn fetch_server_card(&self, url: &str) -> Result<FetchedServerCard, DiscoveryError> {
        self.fetch_card_at(parse_http_url(url)?).await
    }

    /// Fetches and validates the AI Catalog at `url`. Use
    /// [`well_known_ai_catalog_url`] for a host's conventional location.
    pub async fn fetch_ai_catalog(&self, url: &str) -> Result<AiCatalog, DiscoveryError> {
        let (url, body) = self
            .get(parse_http_url(url)?, AI_CATALOG_MEDIA_TYPE)
            .await?;
        parse_catalog(url, &body)
    }

    /// Discovers the Server Cards advertised by `url`'s host: fetches its
    /// AI Catalog from `/.well-known/ai-catalog.json`, then reads every
    /// Server Card entry, fetching hosted ones and validating inline ones.
    pub async fn discover(&self, url: &str) -> Result<Discovery, DiscoveryError> {
        let requested = well_known_ai_catalog_url(url)?;
        let (catalog_url, body) = self.get(requested, AI_CATALOG_MEDIA_TYPE).await?;
        let catalog = parse_catalog(catalog_url.clone(), &body)?;

        let mut entries = Vec::new();
        for (index, entry) in catalog.server_card_entries().enumerate() {
            let card = if index >= self.max_cards {
                Err(DiscoveryError::TooManyCards(self.max_cards))
            } else if let Some(card_url) = &entry.url {
                match catalog_url.join(card_url) {
                    Ok(card_url) => self.fetch_card_at(card_url).await,
                    Err(_) => Err(DiscoveryError::InvalidUrl(card_url.clone())),
                }
            } else {
                inline_card(&catalog_url, entry.data.clone().unwrap_or_default())
            };
            entries.push(DiscoveredEntry {
                identifier: entry.identifier.clone(),
                card,
            });
        }
        Ok(Discovery {
            catalog_url,
            catalog,
            entries,
        })
    }

    async fn fetch_card_at(&self, url: Url) -> Result<FetchedServerCard, DiscoveryError> {
        let (url, body) = self.get(url, SERVER_CARD_MEDIA_TYPE).await?;
        let card = ServerCard::from_json(&body)
            .map_err(|error| DiscoveryError::from_card(url.clone(), error))?;
        Ok(FetchedServerCard {
            card,
            source: CardSource::Hosted(url),
        })
    }

    /// Returns the final URL, after same-origin redirects, and the body.
    async fn get(&self, url: Url, media_type: &str) -> Result<(Url, Bytes), DiscoveryError> {
        let fetch_url = FetchRequestUrl::from_policy_url(url, &self.policy)?;

        let mut response = self
            .http
            .get(fetch_url.as_url().clone())
            .header(
                header::ACCEPT,
                format!("{media_type}, application/json;q=0.9"),
            )
            .send()
            .await?;
        let status = response.status();
        let requested = fetch_url.into_url();
        if status.is_redirection() {
            return Err(DiscoveryError::CrossOriginRedirect(requested));
        }
        if !status.is_success() {
            return Err(DiscoveryError::Status {
                url: requested,
                status,
            });
        }

        let final_url = response.url().clone();
        let limit = self.max_body_bytes;
        let too_large = || DiscoveryError::TooLarge {
            url: final_url.clone(),
            limit,
        };
        if response
            .content_length()
            .is_some_and(|len| len > limit as u64)
        {
            return Err(too_large());
        }
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await? {
            if body.len() + chunk.len() > limit {
                return Err(too_large());
            }
            body.extend_from_slice(&chunk);
        }
        Ok((final_url, Bytes::from(body)))
    }
}

fn parse_catalog(url: Url, body: &[u8]) -> Result<AiCatalog, DiscoveryError> {
    let catalog: AiCatalog =
        serde_json::from_slice(body).map_err(|source| DiscoveryError::Malformed {
            url: url.clone(),
            source,
        })?;
    catalog
        .validate()
        .map_err(|errors| DiscoveryError::Invalid { url, errors })?;
    Ok(catalog)
}

fn inline_card(
    catalog_url: &Url,
    data: serde_json::Value,
) -> Result<FetchedServerCard, DiscoveryError> {
    let to_error = |error| DiscoveryError::from_card(catalog_url.clone(), error);
    let card: ServerCard = serde_json::from_value(data)
        .map_err(|source| to_error(ServerCardError::Malformed(source)))?;
    card.validate()
        .map_err(|errors| to_error(ServerCardError::Invalid(errors)))?;
    Ok(FetchedServerCard {
        card,
        source: CardSource::Inline(catalog_url.clone()),
    })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use serde_json::json;

    use super::*;
    use crate::Remote;

    fn resolved(url: &str) -> ResolvedRemote {
        let info = json!({ "webhooks": { "egressIpRanges": ["203.0.113.0/24"] } });
        Remote::streamable_http(url)
            .with_extension_info(
                "io.modelcontextprotocol/events",
                info.as_object().unwrap().clone(),
            )
            .resolve(&BTreeMap::new())
            .unwrap()
    }

    fn fetched(source: CardSource) -> FetchedServerCard {
        FetchedServerCard {
            card: ServerCard::new("com.example/weather", "1.0.0", "Forecasts"),
            source,
        }
    }

    #[test]
    fn extension_info_is_trusted_only_from_the_remote_origin_over_https() {
        let at = |url: &str| Url::parse(url).unwrap();
        let remote = resolved("https://mcp.example.com/mcp");

        let same_origin = fetched(CardSource::Hosted(at(
            "https://mcp.example.com/mcp/server-card",
        )));
        assert!(same_origin.trusted_extensions_info(&remote).is_some());

        for untrusted in [
            CardSource::Hosted(at("https://cards.example.com/weather")),
            CardSource::Hosted(at("https://mcp.example.com:8443/mcp/server-card")),
            CardSource::Inline(at("https://mcp.example.com/.well-known/ai-catalog.json")),
        ] {
            assert!(
                fetched(untrusted)
                    .trusted_extensions_info(&remote)
                    .is_none()
            );
        }

        let plain_http = resolved("http://localhost:8080/mcp");
        let local = fetched(CardSource::Hosted(at(
            "http://localhost:8080/mcp/server-card",
        )));
        assert!(local.trusted_extensions_info(&plain_http).is_none());
    }
}
