#![cfg_attr(docsrs, feature(doc_cfg))]
#![doc = include_str!("../README.md")]

mod card;
pub mod catalog;
#[cfg(feature = "client")]
#[cfg_attr(docsrs, doc(cfg(feature = "client")))]
pub mod client;
mod reconcile;
mod resolve;
#[cfg(feature = "server")]
#[cfg_attr(docsrs, doc(cfg(feature = "server")))]
pub mod server;
mod validate;

pub use card::{
    Input, InputFormat, KeyValueInput, Remote, RemoteTransport, Repository, SERVER_CARD_MEDIA_TYPE,
    SERVER_CARD_PATH_SUFFIX, SERVER_CARD_SCHEMA_URL, ServerCard, ServerCardError, server_card_url,
};
pub use catalog::{AiCatalog, CatalogEntry};
pub use reconcile::Mismatch;
pub use resolve::{ResolveError, ResolvedHeader, ResolvedRemote};
pub use validate::{ValidationError, ValidationErrors};
