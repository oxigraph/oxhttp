//! The HTTP model encoded in Rust type system.
//!
//! This module re-exports the [`http`](https://docs.rs/http) crate and provides
//! [`BodyFraming`] and [`BodySource`] for outgoing bodies.
#![cfg_attr(feature = "server", doc = "Servers receive a [`ReceivedRequestBody`].")]
#![cfg_attr(
    feature = "client",
    doc = "Clients receive a [`ReceivedResponseBody`]."
)]
//! The main entry points are [`Request`] and [`Response`].
mod body_source;

#[cfg(feature = "client")]
pub use crate::client::body::ReceivedResponseBody;
#[cfg(feature = "server")]
pub use crate::server::body::ReceivedRequestBody;
pub use body_source::{BodyFraming, BodySource};
pub use http::*;
