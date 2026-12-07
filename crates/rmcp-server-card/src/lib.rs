#![cfg_attr(docsrs, feature(doc_cfg))]
#![doc = include_str!("../README.md")]

mod card;
pub mod catalog;
mod validate;

pub use card::{
    Input, InputFormat, KeyValueInput, Remote, RemoteTransport, Repository, SERVER_CARD_MEDIA_TYPE,
    SERVER_CARD_PATH_SUFFIX, SERVER_CARD_SCHEMA_URL, ServerCard, ServerCardError, server_card_url,
};
pub use catalog::{AiCatalog, CatalogEntry};
pub use validate::{ValidationError, ValidationErrors};
