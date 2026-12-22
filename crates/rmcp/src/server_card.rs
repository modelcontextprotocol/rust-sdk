//! Experimental SEP-2127 Server Cards and AI Catalog discovery.
//!
//! Cards only describe remote endpoints. Treat their contents as advisory and
//! prefer the live MCP connection when information disagrees.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize, de};
use serde_json::Value;
use url::Url;

use crate::model::{Icon, JsonObject};

#[cfg(feature = "server-card-client")]
pub mod client;
#[cfg(feature = "server-card-server")]
pub mod server;

pub const AI_CATALOG_PATH: &str = "/.well-known/ai-catalog.json";
pub const AI_CATALOG_MEDIA_TYPE: &str = "application/ai-catalog+json";
pub const SERVER_CARD_MEDIA_TYPE: &str = "application/mcp-server-card+json";
pub const SERVER_CARD_SCHEMA: &str =
    "https://static.modelcontextprotocol.io/schemas/v1/server-card.schema.json";

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ValidationError {
    #[error("invalid Server Card field: {0}")]
    Card(&'static str),
    #[error("invalid AI Catalog field: {0}")]
    Catalog(&'static str),
    #[error("expected an absolute HTTP(S) URL with no credentials or fragment")]
    HttpUrl,
}

/// A v1 Server Card. Use [`Self::validate`] before publishing a card assembled by hand.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct ServerCard {
    #[serde(rename = "$schema")]
    pub schema: String,
    pub name: String,
    pub version: String,
    pub description: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub website_url: Option<Url>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repository: Option<Repository>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub icons: Option<Vec<Icon>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remotes: Option<Vec<Remote>>,
    #[serde(rename = "_meta", skip_serializing_if = "Option::is_none")]
    pub meta: Option<JsonObject>,
}

impl ServerCard {
    pub fn new(
        name: impl Into<String>,
        version: impl Into<String>,
        description: impl Into<String>,
    ) -> Result<Self, ValidationError> {
        let card = Self {
            schema: SERVER_CARD_SCHEMA.to_owned(),
            name: name.into(),
            version: version.into(),
            description: description.into(),
            title: None,
            website_url: None,
            repository: None,
            icons: None,
            remotes: None,
            meta: None,
        };
        card.validate()?;
        Ok(card)
    }

    pub fn validate(&self) -> Result<(), ValidationError> {
        let valid_name = self.name.split_once('/').is_some_and(|(namespace, name)| {
            !namespace.is_empty()
                && !name.is_empty()
                && namespace
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b".-".contains(&b))
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        });
        if self.schema != SERVER_CARD_SCHEMA {
            return Err(ValidationError::Card("$schema"));
        }
        if self.name.len() > 200 || !valid_name {
            return Err(ValidationError::Card("name"));
        }
        if self.version.chars().count() > 255 || is_version_range(&self.version) {
            return Err(ValidationError::Card("version"));
        }
        if !valid_label(&self.description) {
            return Err(ValidationError::Card("description"));
        }
        if self
            .title
            .as_deref()
            .is_some_and(|title| !valid_label(title))
        {
            return Err(ValidationError::Card("title"));
        }
        if let Some(icons) = &self.icons {
            for icon in icons {
                Url::parse(&icon.src).map_err(|_| ValidationError::Card("icons[].src"))?;
            }
        }
        if let Some(remotes) = &self.remotes {
            for remote in remotes {
                remote.validate()?;
            }
        }
        Ok(())
    }
}

fn valid_label(value: &str) -> bool {
    (1..=100).contains(&value.chars().count())
}

fn is_version_range(version: &str) -> bool {
    let version = version.trim();
    if version.starts_with(['^', '~', '<', '>', '=']) || version.contains(" || ") {
        return true;
    }
    let mut parts = version.split('.');
    parts.next().is_some_and(digits)
        && parts.clone().any(|part| matches!(part, "x" | "X" | "*"))
        && parts.all(|part| digits(part) || matches!(part, "x" | "X" | "*"))
}

fn digits(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit())
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Repository {
    pub url: Url,
    pub source: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subfolder: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
}

impl Repository {
    pub fn new(url: Url, source: impl Into<String>) -> Self {
        Self {
            url,
            source: source.into(),
            subfolder: None,
            id: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[non_exhaustive]
pub enum RemoteTransport {
    StreamableHttp,
    Sse,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct Remote {
    #[serde(rename = "type")]
    pub transport: RemoteTransport,
    /// An HTTP(S) URL or a template containing `{variable}` placeholders.
    pub url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub headers: Option<Vec<HeaderInput>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub variables: Option<BTreeMap<String, Input>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supported_protocol_versions: Option<Vec<String>>,
    /// Advisory metadata. Use the discovery client's trust check for security decisions.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extensions_info: Option<BTreeMap<String, JsonObject>>,
}

impl Remote {
    pub fn new(
        transport: RemoteTransport,
        url: impl Into<String>,
    ) -> Result<Self, ValidationError> {
        let remote = Self {
            transport,
            url: url.into(),
            headers: None,
            variables: None,
            supported_protocol_versions: None,
            extensions_info: None,
        };
        remote.validate()?;
        Ok(remote)
    }

    fn validate(&self) -> Result<(), ValidationError> {
        let url = self.url.as_str();
        let valid_start = if let Some(rest) = url.strip_prefix('{') {
            rest.split_once('}').is_some_and(|(name, _)| {
                let mut bytes = name.bytes();
                bytes
                    .next()
                    .is_some_and(|b| b == b'_' || b.is_ascii_alphabetic())
                    && bytes.all(|b| b == b'_' || b.is_ascii_alphanumeric())
            })
        } else {
            url.strip_prefix("https://")
                .or_else(|| url.strip_prefix("http://"))
                .is_some_and(|rest| !rest.is_empty())
        };
        if !valid_start || url.chars().any(char::is_whitespace) {
            return Err(ValidationError::Card("remotes[].url"));
        }
        if self
            .extensions_info
            .as_ref()
            .is_some_and(|extensions| !extensions.keys().all(|key| valid_extension_id(key)))
        {
            return Err(ValidationError::Card("remotes[].extensionsInfo"));
        }
        Ok(())
    }
}

fn valid_extension_id(key: &str) -> bool {
    let Some((prefix, name)) = key.split_once('/') else {
        return false;
    };
    prefix.split('.').all(|label| {
        label
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphabetic)
            && label
                .as_bytes()
                .last()
                .is_some_and(u8::is_ascii_alphanumeric)
            && label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    }) && (name.is_empty()
        || (name
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
            && name
                .as_bytes()
                .last()
                .is_some_and(u8::is_ascii_alphanumeric)
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum InputFormat {
    Boolean,
    Filepath,
    Number,
    String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct Input {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_required: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_secret: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub format: Option<InputFormat>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub choices: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub placeholder: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct HeaderInput {
    pub name: String,
    #[serde(flatten)]
    pub input: Input,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub variables: Option<BTreeMap<String, Input>>,
}

impl HeaderInput {
    pub fn new(name: impl Into<String>, input: Input) -> Self {
        Self {
            name: name.into(),
            input,
            variables: None,
        }
    }
}

/// The MCP Server Card entries in an AI Catalog. Other artifact types are ignored on read.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct AiCatalog {
    pub spec_version: String,
    #[serde(deserialize_with = "deserialize_card_entries")]
    pub entries: Vec<CatalogEntry>,
}

impl AiCatalog {
    pub fn new(entries: Vec<CatalogEntry>) -> Self {
        Self {
            spec_version: "1.0".to_owned(),
            entries,
        }
    }

    pub fn validate(&self) -> Result<(), ValidationError> {
        if self.spec_version != "1.0" {
            return Err(ValidationError::Catalog("specVersion"));
        }
        for entry in &self.entries {
            entry.validate()?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum CardSource {
    Hosted(Url),
    Inline(Box<ServerCard>),
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(into = "WireEntry")]
#[non_exhaustive]
pub struct CatalogEntry {
    pub identifier: String,
    pub source: CardSource,
}

impl CatalogEntry {
    pub fn new(identifier: impl Into<String>, source: CardSource) -> Result<Self, ValidationError> {
        let entry = Self {
            identifier: identifier.into(),
            source,
        };
        entry.validate()?;
        Ok(entry)
    }

    fn validate(&self) -> Result<(), ValidationError> {
        if self.identifier.trim().is_empty() {
            return Err(ValidationError::Catalog("entries[].identifier"));
        }
        match &self.source {
            CardSource::Hosted(url) => validate_http_url(url),
            CardSource::Inline(card) => card.validate(),
        }
    }
}

#[derive(Serialize)]
struct WireEntry {
    identifier: String,
    #[serde(rename = "type")]
    media_type: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    url: Option<Url>,
    #[serde(skip_serializing_if = "Option::is_none")]
    data: Option<Box<ServerCard>>,
}

impl From<CatalogEntry> for WireEntry {
    fn from(entry: CatalogEntry) -> Self {
        let (url, data) = match entry.source {
            CardSource::Hosted(url) => (Some(url), None),
            CardSource::Inline(card) => (None, Some(card)),
        };
        Self {
            identifier: entry.identifier,
            media_type: SERVER_CARD_MEDIA_TYPE,
            url,
            data,
        }
    }
}

fn deserialize_card_entries<'de, D>(deserializer: D) -> Result<Vec<CatalogEntry>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    struct Entry {
        identifier: String,
        #[serde(flatten)]
        fields: JsonObject,
    }

    Vec::<JsonObject>::deserialize(deserializer)?
        .into_iter()
        .filter_map(|obj| match obj.get("type") {
            Some(Value::String(media_type)) if media_type == SERVER_CARD_MEDIA_TYPE => {
                Some(Ok(obj))
            }
            Some(Value::String(_)) => None,
            _ => Some(Err(de::Error::custom(
                "catalog entry requires a string type",
            ))),
        })
        .map(|obj| {
            let entry: Entry =
                serde_json::from_value(Value::Object(obj?)).map_err(de::Error::custom)?;
            let source = match (entry.fields.get("url"), entry.fields.get("data")) {
                (Some(url), None) => CardSource::Hosted(
                    serde_json::from_value(url.clone()).map_err(de::Error::custom)?,
                ),
                (None, Some(card)) => CardSource::Inline(
                    serde_json::from_value(card.clone()).map_err(de::Error::custom)?,
                ),
                _ => {
                    return Err(de::Error::custom(
                        "catalog entry requires exactly one of url or data",
                    ));
                }
            };
            CatalogEntry::new(entry.identifier, source).map_err(de::Error::custom)
        })
        .collect()
}

fn validate_http_url(url: &Url) -> Result<(), ValidationError> {
    if !matches!(url.scheme(), "http" | "https")
        || url.host().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
    {
        return Err(ValidationError::HttpUrl);
    }
    Ok(())
}

/// Derive the recommended hosted card URL from a Streamable HTTP endpoint.
pub fn server_card_url(endpoint: &Url) -> Result<Url, ValidationError> {
    let mut url = endpoint.clone();
    url.set_fragment(None);
    validate_http_url(&url)?;
    let path = format!("{}/server-card", url.path().trim_end_matches('/'));
    url.set_path(&path);
    url.set_query(None);
    Ok(url)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn validates_v1_identity_and_remote_transport() {
        for name in [
            "no-namespace",
            "/missing",
            "extra/slash/here",
            "name space/svc",
        ] {
            assert!(ServerCard::new(name, "1.0.0", "Weather").is_err());
        }
        for version in ["^1.0.0", ">=1.0.0", "1.x", "1.*"] {
            assert!(ServerCard::new("com.example/weather", version, "Weather").is_err());
        }
        assert!(ServerCard::new("com.example/weather", "nightly", "Weather").is_ok());
        assert!(Remote::new(RemoteTransport::StreamableHttp, "{region}/mcp").is_ok());
        assert!(Remote::new(RemoteTransport::StreamableHttp, "file:///mcp").is_err());
        assert!(
            serde_json::from_value::<Remote>(
                json!({"type": "stdio", "url": "https://example.com"})
            )
            .is_err()
        );
    }

    #[test]
    fn catalog_requires_exactly_one_card_source_and_ignores_other_types() {
        let hosted = json!({
            "identifier": "urn:air:example.com:mcp:weather",
            "type": SERVER_CARD_MEDIA_TYPE,
            "url": "https://example.com/mcp/server-card"
        });
        let inline = json!({
            "$schema": SERVER_CARD_SCHEMA,
            "name": "com.example/weather",
            "version": "1.0.0",
            "description": "Weather forecasts"
        });
        let catalog = |entries| {
            serde_json::from_value::<AiCatalog>(json!({
                "specVersion": "1.0", "entries": entries
            }))
        };
        let parsed = catalog(json!([hosted, {"type": "application/other", "data": {}}])).unwrap();
        assert_eq!(parsed.entries.len(), 1);
        assert_eq!(serde_json::to_value(&parsed).unwrap()["entries"][0], hosted);

        let mut entry = hosted;
        entry["data"] = inline.clone();
        assert!(catalog(json!([entry])).is_err());
        entry["url"] = Value::Null;
        assert!(catalog(json!([entry])).is_err());
        entry.as_object_mut().unwrap().remove("url");
        assert!(catalog(json!([entry])).is_ok());
        entry.as_object_mut().unwrap().remove("data");
        assert!(catalog(json!([entry])).is_err());
    }

    #[test]
    fn recommended_url_preserves_endpoint_path() {
        let endpoint =
            Url::parse("https://example.com/acme%2Fweather/mcp/?tenant=abc#fragment").unwrap();
        assert_eq!(
            server_card_url(&endpoint).unwrap().as_str(),
            "https://example.com/acme%2Fweather/mcp/server-card"
        );
    }
}
