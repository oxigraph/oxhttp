//! The HTTP model encoded in Rust type system.
//!
//! This module re-exports the [`http`](https://docs.rs/http) crate and provides [`BodySource`] and [`ReceivedBody`].
//!
//! The main entry points are [`Request`] and [`Response`].
mod body_source;

pub use crate::io::ReceivedBody;
pub use body_source::{BodyFraming, BodySource};
pub use http::*;
