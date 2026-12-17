//! AI Catalogs: how a domain advertises the Server Cards it hosts or refers to.
//!
//! Only the members MCP discovery relies on are typed. Every other member of
//! the [AI Catalog](https://github.com/Agent-Card/ai-catalog) format, such as
//! `host`, `publisher` or `trustManifest`, is kept in `extra` so a catalog
//! round-trips unchanged.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::{
    card::{SERVER_CARD_MEDIA_TYPE, ServerCard},
    validate::{ValidationErrors, Validator},
};

/// Media type of an AI Catalog document.
pub const AI_CATALOG_MEDIA_TYPE: &str = "application/ai-catalog+json";

/// Where a host publishes its AI Catalog for domain-level discovery.
pub const AI_CATALOG_WELL_KNOWN_PATH: &str = "/.well-known/ai-catalog.json";

/// The AI Catalog format version this crate writes.
pub const AI_CATALOG_SPEC_VERSION: &str = "1.0";

/// Returns the catalog identifier for a Server Card name:
/// `com.example/weather` becomes `urn:air:example.com:mcp:weather`.
///
/// Returns `None` when `name` is not `namespace/name`.
pub fn server_card_identifier(name: &str) -> Option<String> {
    let (namespace, server) = name.split_once('/')?;
    if namespace.is_empty() || server.is_empty() || server.contains('/') {
        return None;
    }
    let publisher: Vec<&str> = namespace.rsplit('.').collect();
    Some(format!("urn:air:{}:mcp:{server}", publisher.join(".")))
}

/// A list of AI artifacts a host advertises.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct AiCatalog {
    /// Catalog format version, `Major.Minor`.
    pub spec_version: String,
    /// The advertised artifacts; may include types other than Server Cards.
    pub entries: Vec<CatalogEntry>,
    /// Catalog members this crate does not model.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl AiCatalog {
    /// Creates a catalog in the current format version.
    pub fn new(entries: Vec<CatalogEntry>) -> Self {
        Self {
            spec_version: AI_CATALOG_SPEC_VERSION.to_owned(),
            entries,
            extra: Map::new(),
        }
    }

    /// The entries that describe MCP Server Cards.
    pub fn server_card_entries(&self) -> impl Iterator<Item = &CatalogEntry> {
        self.entries.iter().filter(|entry| entry.is_server_card())
    }

    /// Checks the format version and that every entry carries exactly one of
    /// `url` or `data`.
    pub fn validate(&self) -> Result<(), ValidationErrors> {
        let mut v = Validator::default();
        let is_major_minor = self
            .spec_version
            .split_once('.')
            .is_some_and(|(major, minor)| {
                [major, minor]
                    .iter()
                    .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
            });
        if !is_major_minor {
            v.push("specVersion", "must be `Major.Minor`");
        }
        for (i, entry) in self.entries.iter().enumerate() {
            if entry.url.is_some() == entry.data.is_some() {
                v.push(
                    &format!("entries[{i}]"),
                    "must have exactly one of `url` or `data`",
                );
            }
        }
        v.finish()
    }
}

/// One artifact in an [`AiCatalog`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct CatalogEntry {
    /// Identifier of the artifact, a URN or URI.
    pub identifier: String,
    /// Media type of the artifact, [`SERVER_CARD_MEDIA_TYPE`] for Server Cards.
    #[serde(rename = "type")]
    pub media_type: String,
    /// Where to fetch the artifact; relative URLs resolve against the catalog.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// The artifact itself, inline.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
    /// Entry members this crate does not model.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl CatalogEntry {
    /// An entry pointing at a hosted Server Card, identified from the card's name.
    ///
    /// Returns `None` when `card_name` is not `namespace/name`.
    pub fn server_card_at(card_name: &str, url: impl Into<String>) -> Option<Self> {
        Some(Self {
            identifier: server_card_identifier(card_name)?,
            media_type: SERVER_CARD_MEDIA_TYPE.to_owned(),
            url: Some(url.into()),
            data: None,
            extra: Map::new(),
        })
    }

    /// An entry carrying a Server Card inline.
    ///
    /// Returns `None` when the card's name is not `namespace/name`.
    pub fn inline_server_card(card: &ServerCard) -> Option<Self> {
        Some(Self {
            identifier: server_card_identifier(&card.name)?,
            media_type: SERVER_CARD_MEDIA_TYPE.to_owned(),
            url: None,
            data: Some(serde_json::to_value(card).expect("a Server Card serializes to JSON")),
            extra: Map::new(),
        })
    }

    /// Whether the entry describes an MCP Server Card.
    pub fn is_server_card(&self) -> bool {
        self.media_type == SERVER_CARD_MEDIA_TYPE
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn identifiers_reverse_the_namespace() {
        assert_eq!(
            server_card_identifier("com.example/weather").as_deref(),
            Some("urn:air:example.com:mcp:weather")
        );
        assert_eq!(
            server_card_identifier("io.github.octo/tools").as_deref(),
            Some("urn:air:octo.github.io:mcp:tools")
        );
        assert_eq!(server_card_identifier("weather"), None);
        assert_eq!(server_card_identifier("a/b/c"), None);
    }

    #[test]
    fn unknown_members_round_trip() {
        let document = json!({
            "specVersion": "1.0",
            "host": { "displayName": "Example" },
            "entries": [{
                "identifier": "urn:air:example.com:mcp:weather",
                "type": "application/mcp-server-card+json",
                "url": "https://example.com/mcp/server-card",
                "publisher": { "identifier": "example.com", "displayName": "Example" }
            }, {
                "identifier": "urn:air:example.com:a2a:agent",
                "type": "application/a2a-agent-card+json",
                "url": "https://example.com/agent.json"
            }]
        });
        let catalog: AiCatalog = serde_json::from_value(document.clone()).unwrap();
        catalog.validate().unwrap();
        assert_eq!(catalog.server_card_entries().count(), 1);
        assert_eq!(serde_json::to_value(&catalog).unwrap(), document);
    }

    #[test]
    fn entries_need_exactly_one_of_url_or_data() {
        let catalog: AiCatalog = serde_json::from_value(json!({
            "specVersion": "1",
            "entries": [
                { "identifier": "a", "type": "x" },
                { "identifier": "b", "type": "x", "url": "https://e.com", "data": {} }
            ]
        }))
        .unwrap();
        let errors = catalog.validate().unwrap_err().errors;
        let paths: Vec<_> = errors.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(paths, ["specVersion", "entries[0]", "entries[1]"]);
    }
}
