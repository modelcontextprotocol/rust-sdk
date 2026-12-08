//! Deserializes arbitrary bytes as client and server JSON-RPC messages.
//!
//! Any message that parses must serialize again, the result must parse, and a
//! second serialization must be identical to the first.
#![no_main]

use libfuzzer_sys::fuzz_target;
use rmcp::model::{ClientJsonRpcMessage, ServerJsonRpcMessage};
use serde::{Serialize, de::DeserializeOwned};

fn check_roundtrip<T: Serialize + DeserializeOwned>(data: &[u8]) {
    let Ok(message) = serde_json::from_slice::<T>(data) else {
        return;
    };
    let first = serde_json::to_vec(&message).expect("parsed message must serialize");
    let reparsed: T = serde_json::from_slice(&first).unwrap_or_else(|error| {
        panic!(
            "serialized message must parse again: {error}\n{}",
            String::from_utf8_lossy(&first)
        )
    });
    let second = serde_json::to_vec(&reparsed).expect("reparsed message must serialize");
    assert_eq!(
        String::from_utf8_lossy(&first),
        String::from_utf8_lossy(&second),
        "serialization must be stable after one roundtrip"
    );
}

fuzz_target!(|data: &[u8]| {
    check_roundtrip::<ClientJsonRpcMessage>(data);
    check_roundtrip::<ServerJsonRpcMessage>(data);
});
