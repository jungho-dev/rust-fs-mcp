//! mod.rs
//! core::web::mod
//!
//! Web layer: the SSRF-guarded HTTP client, bot-challenge detection, fallback sources for
//! challenged pages (second identity, headless browser, archive), search-engine backends, and the dependency-free HTML converters.
//! The http, challenge, fallback, and search items stay reachable as core::web::<item> through glob re-exports.
//!

mod browser;
mod challenge;
mod devtools;
mod dial;
mod dom;
mod entities;
mod fallback;
mod gate;
mod host_memory;
pub mod html;
mod http;
#[cfg(feature = "web-wreq")]
mod profile;
mod search;
#[cfg(feature = "web-wreq")]
mod wreq_transport;

pub use challenge::*;
#[cfg(test)]
pub(crate) use dial::remember_drop;
pub(crate) use dial::{enter_redial_scope, is_redial_scope};
pub use fallback::*;
pub use http::*;
pub use search::*;
