//! Turning a [`Remote`] template into a concrete URL and headers.

use std::collections::BTreeMap;

use serde_json::{Map, Value};
use url::Url;

use crate::{
    card::{Input, Remote, RemoteTransport},
    validate::is_variable_name,
};

/// A remote endpoint with every placeholder filled in, ready to connect to.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct ResolvedRemote {
    /// The transport to use.
    pub transport: RemoteTransport,
    /// The endpoint URL.
    pub url: Url,
    /// Headers to send on every request.
    pub headers: Vec<ResolvedHeader>,
    /// The remote's `extensionsInfo`, copied unverified. See
    /// `FetchedServerCard::trusted_extensions_info` (`client` feature) before
    /// using it for a security decision.
    pub extensions_info: BTreeMap<String, Map<String, Value>>,
}

/// A header value to send.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ResolvedHeader {
    /// Header name.
    pub name: String,
    /// Header value.
    pub value: String,
    /// The card marks the value as secret; store and log it accordingly.
    pub is_secret: bool,
}

/// A remote could not be resolved with the supplied values.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum ResolveError {
    /// A required value was not supplied and has no default.
    #[error("`{0}` is required")]
    Missing(String),
    /// The value is not one of the input's choices.
    #[error("`{name}` must be one of: {}", choices.join(", "))]
    NotAChoice {
        /// The input's name.
        name: String,
        /// The allowed values.
        choices: Vec<String>,
    },
    /// A template references a variable the remote does not declare.
    #[error("`{{{0}}}` is not a declared variable")]
    UndeclaredVariable(String),
    /// A URL variable's value would change more than its own part of the URL.
    #[error("`{0}` may not contain `/`, `?`, `#`, `@`, `\\` or whitespace")]
    UnsafeUrlValue(String),
    /// A header value contains a line break or another control character.
    #[error("the value of header `{0}` contains a control character")]
    UnsafeHeaderValue(String),
    /// The filled-in URL is not an absolute http(s) URL.
    #[error("`{0}` is not an absolute http(s) URL")]
    InvalidUrl(String),
}

impl Remote {
    /// Fills in the URL and headers from `values`.
    ///
    /// `values` holds what the user supplied, keyed by URL variable name, by
    /// header name for a header without a fixed value, and by variable name
    /// for the variables inside header values. Missing optional values fall
    /// back to their default; a header with neither a value nor a default is
    /// left out. A fixed [`Input::value`] cannot be overridden.
    ///
    /// A URL variable's value may not contain `/ ? # @ \` or whitespace,
    /// unless the template starts with that variable, as in `{base_url}/mcp`.
    /// That keeps a value such as a tenant name from moving the request to a
    /// different host or path.
    pub fn resolve(
        &self,
        values: &BTreeMap<String, String>,
    ) -> Result<ResolvedRemote, ResolveError> {
        let url = fill(
            &self.url,
            &self.variables,
            values,
            |name, value, at_start| {
                let unsafe_char = |c: char| matches!(c, '/' | '?' | '#' | '@' | '\\');
                if value.chars().any(char::is_whitespace)
                    || (!at_start && value.contains(unsafe_char))
                {
                    Err(ResolveError::UnsafeUrlValue(name.to_owned()))
                } else {
                    Ok(())
                }
            },
        )?;
        let url = Url::parse(&url)
            .ok()
            .filter(|url| matches!(url.scheme(), "http" | "https") && url.has_host())
            .ok_or(ResolveError::InvalidUrl(url))?;

        let mut headers = Vec::new();
        for header in &self.headers {
            let value = match &header.input.value {
                Some(template) => match fill(template, &header.variables, values, |_, _, _| Ok(()))
                {
                    Err(ResolveError::Missing(_)) if !header.input.is_required => None,
                    filled => Some(filled?),
                },
                None => choose(&header.name, &header.input, values)?,
            };
            let Some(value) = value else { continue };
            if value.chars().any(|c| c.is_control() && c != '\t') {
                return Err(ResolveError::UnsafeHeaderValue(header.name.clone()));
            }
            headers.push(ResolvedHeader {
                name: header.name.clone(),
                value,
                is_secret: header.input.is_secret,
            });
        }

        Ok(ResolvedRemote {
            transport: self.transport,
            url,
            headers,
            extensions_info: self.extensions_info.clone(),
        })
    }
}

/// The value of one input: the fixed value, the supplied value, or the default.
fn choose(
    name: &str,
    input: &Input,
    values: &BTreeMap<String, String>,
) -> Result<Option<String>, ResolveError> {
    let value = input
        .value
        .as_ref()
        .or_else(|| values.get(name))
        .or(input.default.as_ref())
        .cloned();
    match &value {
        None if input.is_required => Err(ResolveError::Missing(name.to_owned())),
        Some(value) if !input.choices.is_empty() && !input.choices.contains(value) => {
            Err(ResolveError::NotAChoice {
                name: name.to_owned(),
                choices: input.choices.clone(),
            })
        }
        _ => Ok(value),
    }
}

/// Replaces every `{name}` in `template` with its variable's value; `check`
/// vets each value and learns whether it starts the template.
fn fill(
    template: &str,
    variables: &BTreeMap<String, Input>,
    values: &BTreeMap<String, String>,
    check: impl Fn(&str, &str, bool) -> Result<(), ResolveError>,
) -> Result<String, ResolveError> {
    let mut filled = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        let Some(close) = rest[open..].find('}').map(|i| open + i) else {
            break;
        };
        let name = &rest[open + 1..close];
        filled.push_str(&rest[..open]);
        if is_variable_name(name) {
            let input = variables
                .get(name)
                .ok_or_else(|| ResolveError::UndeclaredVariable(name.to_owned()))?;
            let value = choose(name, input, values)?
                .ok_or_else(|| ResolveError::Missing(name.to_owned()))?;
            check(name, &value, filled.is_empty())?;
            filled.push_str(&value);
        } else {
            filled.push_str(&rest[open..=close]);
        }
        rest = &rest[close + 1..];
    }
    filled.push_str(rest);
    Ok(filled)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::card::KeyValueInput;

    fn values(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    fn templated() -> Remote {
        Remote::streamable_http("https://{tenant}.example.com/mcp")
            .with_variable(
                "tenant",
                Input::described("Tenant")
                    .required()
                    .with_default("default"),
            )
            .with_header(
                KeyValueInput::new(
                    "Authorization",
                    Input::described("Bearer token")
                        .required()
                        .secret()
                        .with_value("Bearer {token}"),
                )
                .with_variable("token", Input::described("API token").required().secret()),
            )
            .with_header(KeyValueInput::new(
                "X-Region",
                Input::described("Region").with_choices(["eu", "us"]),
            ))
    }

    #[test]
    fn fills_url_and_headers() {
        let resolved = templated()
            .resolve(&values(&[
                ("tenant", "acme"),
                ("token", "t0k"),
                ("X-Region", "eu"),
            ]))
            .unwrap();
        assert_eq!(resolved.url.as_str(), "https://acme.example.com/mcp");
        assert_eq!(
            resolved.headers,
            [
                ResolvedHeader {
                    name: "Authorization".into(),
                    value: "Bearer t0k".into(),
                    is_secret: true
                },
                ResolvedHeader {
                    name: "X-Region".into(),
                    value: "eu".into(),
                    is_secret: false
                },
            ]
        );
    }

    #[test]
    fn defaults_and_optional_headers() {
        let resolved = templated().resolve(&values(&[("token", "t0k")])).unwrap();
        assert_eq!(resolved.url.host_str(), Some("default.example.com"));
        assert_eq!(resolved.headers.len(), 1);
    }

    #[test]
    fn reports_bad_values() {
        let remote = templated();
        assert_eq!(
            remote.resolve(&values(&[])),
            Err(ResolveError::Missing("token".into()))
        );
        assert!(matches!(
            remote.resolve(&values(&[("token", "t"), ("X-Region", "mars")])),
            Err(ResolveError::NotAChoice { .. })
        ));
        assert_eq!(
            remote.resolve(&values(&[("token", "t"), ("tenant", "evil.com/")])),
            Err(ResolveError::UnsafeUrlValue("tenant".into()))
        );
        assert_eq!(
            remote.resolve(&values(&[("token", "t\r\nX-Injected: 1")])),
            Err(ResolveError::UnsafeHeaderValue("Authorization".into()))
        );
    }

    #[test]
    fn leading_variables_may_hold_a_base_url() {
        let remote = Remote::streamable_http("{base_url}/mcp")
            .with_variable("base_url", Input::described("Base URL").required());
        let resolved = remote
            .resolve(&values(&[(
                "base_url",
                "https://mcp.internal.example:8443/v2",
            )]))
            .unwrap();
        assert_eq!(
            resolved.url.as_str(),
            "https://mcp.internal.example:8443/v2/mcp"
        );
        assert!(matches!(
            remote.resolve(&values(&[("base_url", "ftp://files")])),
            Err(ResolveError::InvalidUrl(_))
        ));
    }

    #[test]
    fn optional_templated_headers_are_dropped_without_their_variables() {
        let remote = Remote::streamable_http("https://mcp.example.com/mcp").with_header(
            KeyValueInput::new(
                "Authorization",
                Input::described("Optional token").with_value("Bearer {token}"),
            )
            .with_variable("token", Input::described("API token").secret()),
        );
        assert!(remote.resolve(&values(&[])).unwrap().headers.is_empty());
    }

    #[test]
    fn undeclared_variables_are_errors() {
        let remote = Remote::streamable_http("https://{region}.example.com/mcp");
        assert_eq!(
            remote.resolve(&values(&[("region", "eu")])),
            Err(ResolveError::UndeclaredVariable("region".into()))
        );
    }
}
