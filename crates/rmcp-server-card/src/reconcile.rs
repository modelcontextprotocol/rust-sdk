//! Comparing a Server Card with what the server reports once connected.
//!
//! A card is read before connecting, so its claims are unverified. The spec
//! makes the live connection authoritative: clients should check the card
//! against it and prefer the live values where they differ.

use rmcp::model::{Implementation, ProtocolVersion};

use crate::card::{Remote, ServerCard};

/// A card field that disagrees with the live server.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Mismatch {
    /// The card field, such as `version` or `remotes.supportedProtocolVersions`.
    pub field: &'static str,
    /// What the card declares.
    pub card: String,
    /// What the server reported.
    pub live: String,
}

impl ServerCard {
    /// Lists where this card disagrees with the live `serverInfo` and the
    /// negotiated protocol version. Pass the `remote` the connection used to
    /// also check that its declared protocol versions include the negotiated
    /// one.
    ///
    /// Names are not compared: a card's name is reverse-DNS, while
    /// `serverInfo.name` is free-form. Optional fields are compared only when
    /// both sides set them.
    pub fn reconcile(
        &self,
        server_info: &Implementation,
        protocol_version: &ProtocolVersion,
        remote: Option<&Remote>,
    ) -> Vec<Mismatch> {
        let mut mismatches = Vec::new();
        let mut compare = |field, card: Option<&str>, live: Option<&str>| {
            if let (Some(card), Some(live)) = (card, live)
                && card != live
            {
                mismatches.push(Mismatch {
                    field,
                    card: card.to_owned(),
                    live: live.to_owned(),
                });
            }
        };
        compare("version", Some(&self.version), Some(&server_info.version));
        compare(
            "description",
            Some(&self.description),
            server_info.description.as_deref(),
        );
        compare("title", self.title.as_deref(), server_info.title.as_deref());
        compare(
            "websiteUrl",
            self.website_url.as_deref(),
            server_info.website_url.as_deref(),
        );

        let negotiated = protocol_version.to_string();
        if let Some(remote) = remote {
            let declared = &remote.supported_protocol_versions;
            if !declared.is_empty() && !declared.contains(&negotiated) {
                mismatches.push(Mismatch {
                    field: "remotes.supportedProtocolVersions",
                    card: declared.join(", "),
                    live: negotiated,
                });
            }
        }
        mismatches
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_differences_and_ignores_unset_fields() {
        let card = ServerCard::new("com.example/weather", "1.2.0", "Forecasts by city")
            .with_title("Weather");
        let remote = Remote::streamable_http("https://mcp.example.com/mcp")
            .with_supported_protocol_versions(["2025-06-18"]);
        let mut live = Implementation::new("weather-server", "1.3.0");
        live.description = Some("Forecasts by city".to_owned());

        let mismatches = card.reconcile(&live, &ProtocolVersion::V_2025_06_18, Some(&remote));
        assert_eq!(
            mismatches,
            [Mismatch {
                field: "version",
                card: "1.2.0".into(),
                live: "1.3.0".into()
            }]
        );

        let mismatches = card.reconcile(&live, &ProtocolVersion::V_2025_03_26, Some(&remote));
        assert_eq!(mismatches.len(), 2);
        assert_eq!(mismatches[1].field, "remotes.supportedProtocolVersions");
        assert_eq!(mismatches[1].live, "2025-03-26");
    }
}
