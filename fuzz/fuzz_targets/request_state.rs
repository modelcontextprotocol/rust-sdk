//! Opens arbitrary and tampered `requestState` tokens.
//!
//! Random bytes cannot pass the HMAC check, so the target also seals a payload:
//! the token must open to that payload, and must be rejected once a byte or the
//! associated data changes.
#![no_main]

use std::sync::LazyLock;

use libfuzzer_sys::{
    arbitrary::{self, Arbitrary},
    fuzz_target,
};
use rmcp::model::{RequestStateCodec, SealOptions};

static RS2: LazyLock<RequestStateCodec> = LazyLock::new(|| {
    keyring()
        .with_rs1_fallback("old")
        .expect("fallback key must exist")
});
static RS1: LazyLock<RequestStateCodec> = LazyLock::new(|| {
    keyring()
        .with_rs1_signing("old")
        .expect("signing key must exist")
});

fn keyring() -> RequestStateCodec {
    RequestStateCodec::new_with_keyring("new", [("old", [1; 32]), ("new", [2; 32])])
        .expect("keyring must be valid")
}

#[derive(Arbitrary, Debug)]
struct Input<'a> {
    token: &'a str,
    legacy: bool,
    payload: &'a [u8],
    associated_data: &'a [u8],
    other_associated_data: &'a [u8],
    position: usize,
    replacement: u8,
}

fuzz_target!(|input: Input<'_>| {
    let codec = if input.legacy { &*RS1 } else { &*RS2 };
    let _ = codec.open_with(input.token, input.associated_data);

    let options = SealOptions::new().associated_data(input.associated_data);
    let sealed = codec.seal_with(input.payload, &options);
    let opened = codec
        .open_with(&sealed, input.associated_data)
        .expect("sealed token must open");
    assert_eq!(opened, input.payload);

    if input.other_associated_data != input.associated_data {
        assert!(
            codec
                .open_with(&sealed, input.other_associated_data)
                .is_err(),
            "token must be bound to its associated data"
        );
    }

    let mut tampered = sealed.clone().into_bytes();
    let position = input.position % tampered.len();
    tampered[position] = input.replacement;
    if let Ok(tampered) = String::from_utf8(tampered)
        && tampered != sealed
    {
        assert!(
            codec.open_with(&tampered, input.associated_data).is_err(),
            "tampered token must be rejected: {tampered}"
        );
    }
});
