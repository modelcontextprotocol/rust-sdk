//! Checks the types against the example documents of `ext-server-card`,
//! vendored in `tests/fixtures` from commit
//! 28db12c9b4a379489d46e49bf1bd4a991f05c9b7.

use std::{fs, path::PathBuf};

use rmcp_server_card::{
    Input, KeyValueInput, Remote, RemoteTransport, ServerCard, ServerCardError,
};
use serde_json::{Value, json};

fn fixtures(kind: &str) -> Vec<(String, Vec<u8>)> {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(kind);
    let mut files: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| {
            let path = entry.unwrap().path();
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            (name, fs::read(path).unwrap())
        })
        .collect();
    files.sort();
    assert!(!files.is_empty());
    files
}

#[test]
fn valid_examples_parse_validate_and_round_trip() {
    for (name, bytes) in fixtures("valid") {
        let card = ServerCard::from_json(&bytes).unwrap_or_else(|e| panic!("{name}: {e}"));
        let original: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(serde_json::to_value(&card).unwrap(), original, "{name}");
    }
}

#[test]
fn invalid_examples_are_rejected() {
    for (name, bytes) in fixtures("invalid") {
        assert!(
            ServerCard::from_json(&bytes).is_err(),
            "{name} was accepted"
        );
    }
}

#[test]
fn rule_violations_are_reported_together() {
    let card = ServerCard::from_json(
        json!({
            "$schema": "https://static.modelcontextprotocol.io/schemas/v1/server.schema.json",
            "name": "nope",
            "version": "^1.0",
            "description": "",
            "remotes": [{
                "type": "sse",
                "url": "mcp.example.com",
                "extensionsInfo": { "events": {} }
            }]
        })
        .to_string()
        .as_bytes(),
    );
    let Err(ServerCardError::Invalid(errors)) = card else {
        panic!("expected rule violations, got {card:?}");
    };
    let paths: Vec<_> = errors.errors.iter().map(|e| e.path.as_str()).collect();
    assert_eq!(
        paths,
        [
            "$schema",
            "name",
            "version",
            "description",
            "remotes[0].url",
            "remotes[0].extensionsInfo"
        ]
    );
}

#[test]
fn built_card_matches_the_templated_example() {
    let card = ServerCard::new(
        "example-org/with-remote",
        "2.1.0",
        "Server Card with a templated remote endpoint and headers.",
    )
    .with_title("Example Remote Server")
    .with_website_url("https://example.com")
    .with_remote(
        Remote::streamable_http("https://{tenant}.example.com/mcp")
            .with_header(
                KeyValueInput::new(
                    "Authorization",
                    Input::described("Bearer token for the remote endpoint.")
                        .required()
                        .secret()
                        .with_value("Bearer {token}"),
                )
                .with_variable(
                    "token",
                    Input::described("API token issued by Example Inc.")
                        .required()
                        .secret(),
                ),
            )
            .with_variable(
                "tenant",
                Input::described("Tenant subdomain.")
                    .required()
                    .with_default("default"),
            )
            .with_supported_protocol_versions(["2025-06-18", "2025-11-25"]),
    );
    card.validate().unwrap();

    let expected: Value = serde_json::from_slice(
        &fs::read(
            PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/valid/templated-remote.json"),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(serde_json::to_value(&card).unwrap(), expected);
    assert_eq!(card.remotes[0].transport, RemoteTransport::StreamableHttp);
}
