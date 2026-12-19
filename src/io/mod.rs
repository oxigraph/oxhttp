//! Shared HTTP wire-format helpers.

pub(crate) mod content_encoding;
pub(crate) mod decoder;
pub(crate) mod encoder;

/// Capacity for buffers.
///
/// Should be significantly greater than BufWriter capacity to avoid flush in the `copy` method.
pub(super) const BUFFER_CAPACITY: usize = 16 * 1024;
