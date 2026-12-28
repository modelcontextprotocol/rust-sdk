//! The Server Card document and its building blocks.

use std::collections::BTreeMap;

use rmcp::model::{Icon, Implementation};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::validate::{ValidationErrors, Validator};

/// The only `$schema` value a v1 Server Card may declare.
pub const SERVER_CARD_SCHEMA_URL: &str =
    "https://static.modelcontextprotocol.io/schemas/v1/server-card.schema.json";

/// Media type of a Server Card document.
pub const SERVER_CARD_MEDIA_TYPE: &str = "application/mcp-server-card+json";

/// Path appended to a streamable HTTP endpoint to reach its Server Card.
pub const SERVER_CARD_PATH_SUFFIX: &str = "/server-card";

/// Returns the reserved Server Card location for a streamable HTTP endpoint:
/// `https://host/mcp` becomes `https://host/mcp/server-card`.
pub fn server_card_url(streamable_http_url: &str) -> String {
    format!(
        "{}{SERVER_CARD_PATH_SUFFIX}",
        streamable_http_url.trim_end_matches('/')
    )
}

/// A static metadata document describing a remote MCP server, read before
/// connecting to it.
///
/// A card describes identity and remote connectivity only. It never lists
/// tools, resources or prompts, and its runtime-related fields are advisory:
/// the live connection is authoritative (see [`ServerCard::reconcile`]).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct ServerCard {
    /// The schema this document conforms to; must be [`SERVER_CARD_SCHEMA_URL`].
    #[serde(rename = "$schema")]
    pub schema: String,
    /// Reverse-DNS server name with exactly one slash, such as `com.example/weather`.
    pub name: String,
    /// The server's exact version; ranges such as `^1.2.3` are invalid.
    pub version: String,
    /// What the server does, in at most 100 characters.
    pub description: String,
    /// Human-readable display name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Homepage or documentation URL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub website_url: Option<String>,
    /// Where the server's source code lives.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repository: Option<Repository>,
    /// Icons a client can display for the server.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub icons: Vec<Icon>,
    /// The HTTP endpoints the server can be reached at.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub remotes: Vec<Remote>,
    /// Vendor extension metadata with reverse-DNS keys.
    #[serde(rename = "_meta", default, skip_serializing_if = "Option::is_none")]
    pub meta: Option<Map<String, Value>>,
}

impl ServerCard {
    /// Creates a card with the required fields and the v1 `$schema`.
    pub fn new(
        name: impl Into<String>,
        version: impl Into<String>,
        description: impl Into<String>,
    ) -> Self {
        Self {
            schema: SERVER_CARD_SCHEMA_URL.to_owned(),
            name: name.into(),
            version: version.into(),
            description: description.into(),
            title: None,
            website_url: None,
            repository: None,
            icons: Vec::new(),
            remotes: Vec::new(),
            meta: None,
        }
    }

    /// Creates a card from the identity a server already declares in its
    /// `serverInfo`, so the two stay consistent.
    ///
    /// `name` is passed separately because a card's name must be reverse-DNS,
    /// while `serverInfo.name` is free-form. A missing description is left
    /// empty, which [`ServerCard::validate`] rejects.
    pub fn from_implementation(name: impl Into<String>, implementation: &Implementation) -> Self {
        Self {
            title: implementation.title.clone(),
            website_url: implementation.website_url.clone(),
            icons: implementation.icons.clone().unwrap_or_default(),
            ..Self::new(
                name,
                implementation.version.clone(),
                implementation.description.clone().unwrap_or_default(),
            )
        }
    }

    /// Parses a card from JSON and checks it against the v1 rules.
    pub fn from_json(bytes: &[u8]) -> Result<Self, ServerCardError> {
        let card: Self = serde_json::from_slice(bytes)?;
        card.validate()?;
        Ok(card)
    }

    /// Sets the display name.
    pub fn with_title(mut self, title: impl Into<String>) -> Self {
        self.title = Some(title.into());
        self
    }

    /// Sets the homepage or documentation URL.
    pub fn with_website_url(mut self, url: impl Into<String>) -> Self {
        self.website_url = Some(url.into());
        self
    }

    /// Sets the source repository.
    pub fn with_repository(mut self, repository: Repository) -> Self {
        self.repository = Some(repository);
        self
    }

    /// Sets the icons.
    pub fn with_icons(mut self, icons: Vec<Icon>) -> Self {
        self.icons = icons;
        self
    }

    /// Adds a remote endpoint.
    pub fn with_remote(mut self, remote: Remote) -> Self {
        self.remotes.push(remote);
        self
    }

    /// Sets the `_meta` extension metadata.
    pub fn with_meta(mut self, meta: Map<String, Value>) -> Self {
        self.meta = Some(meta);
        self
    }

    /// Checks every v1 rule that the type system does not already enforce and
    /// reports all violations at once.
    pub fn validate(&self) -> Result<(), ValidationErrors> {
        let mut v = Validator::default();
        if self.schema != SERVER_CARD_SCHEMA_URL {
            v.push("$schema", format!("must be {SERVER_CARD_SCHEMA_URL}"));
        }
        v.server_name("name", &self.name);
        v.exact_version("version", &self.version);
        v.char_len("description", &self.description, 1, 100);
        if let Some(title) = &self.title {
            v.char_len("title", title, 1, 100);
        }
        if let Some(url) = &self.website_url {
            v.absolute_uri("websiteUrl", url);
        }
        if let Some(repository) = &self.repository {
            v.absolute_uri("repository.url", &repository.url);
        }
        for (i, icon) in self.icons.iter().enumerate() {
            v.absolute_uri(&format!("icons[{i}].src"), &icon.src);
        }
        for (i, remote) in self.remotes.iter().enumerate() {
            remote.validate_into(&format!("remotes[{i}]"), &mut v);
        }
        v.finish()
    }
}

/// Where a server's source code lives.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct Repository {
    /// URL for browsing and cloning the source.
    pub url: String,
    /// Hosting service, such as `github`.
    pub source: String,
    /// Path from the repository root to the server in a monorepo.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subfolder: Option<String>,
    /// The hosting service's stable repository identifier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
}

impl Repository {
    /// Creates repository metadata.
    pub fn new(url: impl Into<String>, source: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            source: source.into(),
            subfolder: None,
            id: None,
        }
    }
}

/// The transport a remote endpoint speaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[non_exhaustive]
pub enum RemoteTransport {
    /// Streamable HTTP.
    StreamableHttp,
    /// The legacy HTTP+SSE transport.
    Sse,
}

/// An HTTP endpoint the server can be reached at.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct Remote {
    /// The transport served at [`Remote::url`].
    #[serde(rename = "type")]
    pub transport: RemoteTransport,
    /// URL template; `{name}` placeholders are filled from [`Remote::variables`].
    pub url: String,
    /// Headers required or accepted by the endpoint.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub headers: Vec<KeyValueInput>,
    /// Variables referenced as `{name}` in [`Remote::url`].
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub variables: BTreeMap<String, Input>,
    /// MCP protocol versions the endpoint supports.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub supported_protocol_versions: Vec<String>,
    /// Per-extension information a client may need before connecting, keyed
    /// by extension identifier. An entry does not mean the server supports
    /// the extension. Use it for a security decision only through
    /// `FetchedServerCard::trusted_extensions_info` (`client` feature), which
    /// applies the spec's same-origin rule.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extensions_info: BTreeMap<String, Map<String, Value>>,
}

impl Remote {
    /// Creates a remote endpoint.
    pub fn new(transport: RemoteTransport, url: impl Into<String>) -> Self {
        Self {
            transport,
            url: url.into(),
            headers: Vec::new(),
            variables: BTreeMap::new(),
            supported_protocol_versions: Vec::new(),
            extensions_info: BTreeMap::new(),
        }
    }

    /// Creates a streamable HTTP endpoint.
    pub fn streamable_http(url: impl Into<String>) -> Self {
        Self::new(RemoteTransport::StreamableHttp, url)
    }

    /// Adds a header.
    pub fn with_header(mut self, header: KeyValueInput) -> Self {
        self.headers.push(header);
        self
    }

    /// Adds a URL variable.
    pub fn with_variable(mut self, name: impl Into<String>, input: Input) -> Self {
        self.variables.insert(name.into(), input);
        self
    }

    /// Sets the supported protocol versions.
    pub fn with_supported_protocol_versions<S: Into<String>>(
        mut self,
        versions: impl IntoIterator<Item = S>,
    ) -> Self {
        self.supported_protocol_versions = versions.into_iter().map(Into::into).collect();
        self
    }

    /// Adds information for one extension.
    pub fn with_extension_info(
        mut self,
        extension: impl Into<String>,
        info: Map<String, Value>,
    ) -> Self {
        self.extensions_info.insert(extension.into(), info);
        self
    }

    fn validate_into(&self, path: &str, v: &mut Validator) {
        v.url_template(&format!("{path}.url"), &self.url);
        for key in self.extensions_info.keys() {
            v.prefixed_meta_key(&format!("{path}.extensionsInfo"), key);
        }
    }
}

/// How an input's value is interpreted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum InputFormat {
    /// Free text.
    String,
    /// A decimal number.
    Number,
    /// `true` or `false`.
    Boolean,
    /// A path on the user's filesystem.
    Filepath,
}

/// A value the user supplies, or that the card presets, for a URL variable
/// or a header.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct Input {
    /// What the value is for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// The connection fails without this value.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_required: bool,
    /// The value is a secret, such as a token, and should be stored securely.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_secret: bool,
    /// How the value is interpreted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format: Option<InputFormat>,
    /// Value used when the user supplies none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<String>,
    /// Example shown while the user configures the value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placeholder: Option<String>,
    /// Fixed value the user cannot change; `{name}` placeholders are filled
    /// from the enclosing header's variables.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    /// The only values the user may pick from.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub choices: Vec<String>,
}

impl Input {
    /// Creates an input with only a description.
    pub fn described(description: impl Into<String>) -> Self {
        Self {
            description: Some(description.into()),
            ..Self::default()
        }
    }

    /// Marks the input as required.
    pub fn required(mut self) -> Self {
        self.is_required = true;
        self
    }

    /// Marks the input as secret.
    pub fn secret(mut self) -> Self {
        self.is_secret = true;
        self
    }

    /// Sets the default value.
    pub fn with_default(mut self, default: impl Into<String>) -> Self {
        self.default = Some(default.into());
        self
    }

    /// Sets the fixed value.
    pub fn with_value(mut self, value: impl Into<String>) -> Self {
        self.value = Some(value.into());
        self
    }

    /// Restricts the input to these values.
    pub fn with_choices<S: Into<String>>(mut self, choices: impl IntoIterator<Item = S>) -> Self {
        self.choices = choices.into_iter().map(Into::into).collect();
        self
    }
}

/// A header, described as a named [`Input`] whose value may reference its own
/// variables.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct KeyValueInput {
    /// Header name.
    pub name: String,
    /// How the header's value is supplied.
    #[serde(flatten)]
    pub input: Input,
    /// Variables referenced as `{name}` in [`Input::value`].
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub variables: BTreeMap<String, Input>,
}

impl KeyValueInput {
    /// Creates a header input.
    pub fn new(name: impl Into<String>, input: Input) -> Self {
        Self {
            name: name.into(),
            input,
            variables: BTreeMap::new(),
        }
    }

    /// Adds a variable referenced by the header's value.
    pub fn with_variable(mut self, name: impl Into<String>, input: Input) -> Self {
        self.variables.insert(name.into(), input);
        self
    }
}

/// A Server Card could not be parsed or broke a v1 rule.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ServerCardError {
    /// The document is not a Server Card shape.
    #[error("malformed Server Card: {0}")]
    Malformed(#[from] serde_json::Error),
    /// The document parsed but breaks a v1 rule.
    #[error(transparent)]
    Invalid(#[from] ValidationErrors),
}
