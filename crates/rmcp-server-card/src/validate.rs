//! Rule checks for the parts of the v1 schemas that serde cannot express.

use std::fmt;

/// One rule a document breaks.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ValidationError {
    /// JSON path of the offending field, such as `remotes[0].url`.
    pub path: String,
    /// What is wrong with it.
    pub message: String,
}

impl fmt::Display for ValidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.path, self.message)
    }
}

/// Every rule a document breaks.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub struct ValidationErrors {
    /// The violations, in document order.
    pub errors: Vec<ValidationError>,
}

impl fmt::Display for ValidationErrors {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("invalid document: ")?;
        for (i, error) in self.errors.iter().enumerate() {
            if i > 0 {
                f.write_str("; ")?;
            }
            error.fmt(f)?;
        }
        Ok(())
    }
}

#[derive(Default)]
pub(crate) struct Validator {
    errors: Vec<ValidationError>,
}

impl Validator {
    pub(crate) fn push(&mut self, path: &str, message: impl Into<String>) {
        self.errors.push(ValidationError {
            path: path.to_owned(),
            message: message.into(),
        });
    }

    pub(crate) fn finish(self) -> Result<(), ValidationErrors> {
        if self.errors.is_empty() {
            Ok(())
        } else {
            Err(ValidationErrors {
                errors: self.errors,
            })
        }
    }

    pub(crate) fn char_len(&mut self, path: &str, value: &str, min: usize, max: usize) {
        let len = value.chars().count();
        if !(min..=max).contains(&len) {
            self.push(
                path,
                format!("must be {min} to {max} characters, got {len}"),
            );
        }
    }

    /// `^[a-zA-Z0-9.-]+/[a-zA-Z0-9._-]+$`, 3 to 200 characters.
    pub(crate) fn server_name(&mut self, path: &str, name: &str) {
        self.char_len(path, name, 3, 200);
        let valid = name.split_once('/').is_some_and(|(namespace, server)| {
            !namespace.is_empty()
                && !server.is_empty()
                && namespace
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-'))
                && server
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        });
        if !valid {
            self.push(path, "must be a reverse-DNS `namespace/name`");
        }
    }

    /// At most 255 characters and not a range: no `^ ~ | < >` or whitespace
    /// anywhere, and no `x`, `X` or `*` segment before the prerelease part, so
    /// `1.0.0-x` stays valid while `1.x` does not.
    pub(crate) fn exact_version(&mut self, path: &str, version: &str) {
        self.char_len(path, version, 0, 255);
        let has_operator = version
            .chars()
            .any(|c| matches!(c, '^' | '~' | '|' | '<' | '>') || c.is_whitespace());
        let release = version
            .split_once('-')
            .map_or(version, |(release, _)| release);
        let has_wildcard = release
            .split('.')
            .any(|segment| matches!(segment, "x" | "X" | "*"));
        if has_operator || has_wildcard {
            self.push(path, "must be an exact version, not a range");
        }
    }

    pub(crate) fn absolute_uri(&mut self, path: &str, value: &str) {
        if url::Url::parse(value).is_err() {
            self.push(path, "must be an absolute URI");
        }
    }

    /// `^(https?://[^\s]+|\{[a-zA-Z_][a-zA-Z0-9_]*\}[^\s]*)$`
    pub(crate) fn url_template(&mut self, path: &str, template: &str) {
        let rest = template
            .strip_prefix("https://")
            .or_else(|| template.strip_prefix("http://"))
            .filter(|rest| !rest.is_empty())
            .or_else(|| {
                let (variable, rest) = template.strip_prefix('{')?.split_once('}')?;
                is_variable_name(variable).then_some(rest)
            });
        if rest.is_none_or(|rest| rest.chars().any(char::is_whitespace)) {
            self.push(
                path,
                "must start with http://, https:// or a {variable} and contain no whitespace",
            );
        }
    }

    /// A `_meta` key with a mandatory prefix: dot-separated labels and a `/`,
    /// then an optional name.
    pub(crate) fn prefixed_meta_key(&mut self, path: &str, key: &str) {
        let valid = key.split_once('/').is_some_and(|(prefix, name)| {
            !prefix.is_empty() && prefix.split('.').all(is_label) && is_meta_name(name)
        });
        if !valid {
            self.push(
                path,
                format!("key `{key}` must be a prefixed name such as `com.example/feature`"),
            );
        }
    }
}

pub(crate) fn is_variable_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn is_label(label: &str) -> bool {
    let bytes = label.as_bytes();
    match (bytes.first(), bytes.last()) {
        (Some(first), Some(last)) => {
            first.is_ascii_alphabetic()
                && last.is_ascii_alphanumeric()
                && bytes
                    .iter()
                    .all(|b| b.is_ascii_alphanumeric() || *b == b'-')
        }
        _ => false,
    }
}

fn is_meta_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    let (Some(first), Some(last)) = (bytes.first(), bytes.last()) else {
        return true;
    };
    first.is_ascii_alphanumeric()
        && last.is_ascii_alphanumeric()
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn errors(check: impl FnOnce(&mut Validator)) -> usize {
        let mut v = Validator::default();
        check(&mut v);
        v.errors.len()
    }

    #[test]
    fn exact_versions_pass_and_ranges_fail() {
        for ok in ["1.0.0", "2.1.0-alpha", "1.0.0-x", "2026.12.07", "v3"] {
            assert_eq!(errors(|v| v.exact_version("version", ok)), 0, "{ok}");
        }
        for bad in [
            "^1.2.3",
            "~1.2.3",
            ">=1.2.3",
            "1.x",
            "1.*",
            "1.0.0 - 2.0.0",
            "1 || 2",
        ] {
            assert_eq!(errors(|v| v.exact_version("version", bad)), 1, "{bad}");
        }
    }

    #[test]
    fn server_names_need_one_namespace_slash() {
        for ok in [
            "com.example/weather",
            "io.modelcontextprotocol/everything",
            "a-b/c_d.e",
        ] {
            assert_eq!(errors(|v| v.server_name("name", ok)), 0, "{ok}");
        }
        for bad in [
            "no-slash",
            "a/b/c",
            "/weather",
            "com.example/",
            "com_example/x",
        ] {
            assert!(errors(|v| v.server_name("name", bad)) > 0, "{bad}");
        }
    }

    #[test]
    fn url_templates() {
        for ok in [
            "https://mcp.example.com/mcp",
            "http://localhost:8080/mcp",
            "https://{tenant}.example.com/mcp",
            "{base_url}/mcp",
        ] {
            assert_eq!(errors(|v| v.url_template("url", ok)), 0, "{ok}");
        }
        for bad in [
            "ftp://example.com",
            "https://",
            "https://exa mple.com",
            "{1tenant}.example.com",
            "example.com/mcp",
        ] {
            assert_eq!(errors(|v| v.url_template("url", bad)), 1, "{bad}");
        }
    }

    #[test]
    fn extension_keys_need_a_prefix() {
        for ok in ["io.modelcontextprotocol/events", "com.example/", "x/y.z-1"] {
            assert_eq!(errors(|v| v.prefixed_meta_key("k", ok)), 0, "{ok}");
        }
        for bad in [
            "events",
            "/events",
            "1com.example/x",
            "com.example-/x",
            "com/x-",
        ] {
            assert_eq!(errors(|v| v.prefixed_meta_key("k", bad)), 1, "{bad}");
        }
    }
}
