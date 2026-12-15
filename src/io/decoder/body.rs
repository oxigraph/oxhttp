use super::{ChunkedDecoder, ConnectionReader};
use crate::model::{BodyFraming, BodySource, HeaderMap};
#[cfg(feature = "flate2")]
use flate2::read::{DeflateDecoder, GzDecoder};
use std::fmt;
use std::io::{Error, ErrorKind, Read, Result, Take};

/// A body returned by the library in a client response or a server request.
///
/// It implements the [`Read`] API and is [`Send`], [`Sync`] and `'static`.
pub struct ReceivedBody(ReceivedBodyKind);

enum ReceivedBodyKind {
    Empty,
    Sized {
        content: Take<ConnectionReader>,
        total_len: u64,
    },
    Chunked(ChunkedDecoder),
    #[cfg(feature = "flate2")]
    DecodingDeflate(DeflateDecoder<Box<ReceivedBody>>),
    #[cfg(feature = "flate2")]
    DecodingGzip(GzDecoder<Box<ReceivedBody>>),
}

impl ReceivedBody {
    pub(super) fn from_read_and_len(reader: ConnectionReader, len: u64) -> Self {
        Self(ReceivedBodyKind::Sized {
            total_len: len,
            content: reader.take(len),
        })
    }

    pub(super) fn from_chunked(reader: ConnectionReader) -> Self {
        Self(ReceivedBodyKind::Chunked(ChunkedDecoder::new(reader)))
    }

    #[cfg(feature = "flate2")]
    pub(super) fn decode_gzip(self) -> Self {
        Self(ReceivedBodyKind::DecodingGzip(GzDecoder::new(Box::new(
            self,
        ))))
    }

    #[cfg(feature = "flate2")]
    pub(super) fn decode_deflate(self) -> Self {
        Self(ReceivedBodyKind::DecodingDeflate(DeflateDecoder::new(
            Box::new(self),
        )))
    }

    /// The empty body
    pub(super) fn empty() -> Self {
        Self(ReceivedBodyKind::Empty)
    }

    /// The number of bytes in the body (if known).
    #[allow(clippy::len_without_is_empty)]
    #[inline]
    pub fn len(&self) -> Option<u64> {
        match &self.0 {
            ReceivedBodyKind::Empty => Some(0),
            ReceivedBodyKind::Sized { total_len, .. } => Some(*total_len),
            ReceivedBodyKind::Chunked(_) => None,
            #[cfg(feature = "flate2")]
            ReceivedBodyKind::DecodingDeflate(_) | ReceivedBodyKind::DecodingGzip(_) => None,
        }
    }

    /// Returns the chunked transfer encoding trailers once they have been received.
    /// You should fully consume the body before attempting to fetch them.
    #[inline]
    pub fn trailers(&self) -> Option<&HeaderMap> {
        match &self.0 {
            ReceivedBodyKind::Empty | ReceivedBodyKind::Sized { .. } => None,
            ReceivedBodyKind::Chunked(c) => c.trailers(),
            #[cfg(feature = "flate2")]
            ReceivedBodyKind::DecodingDeflate(c) => c.get_ref().trailers(),
            #[cfg(feature = "flate2")]
            ReceivedBodyKind::DecodingGzip(c) => c.get_ref().trailers(),
        }
    }

    /// Reads the full body into a vector.
    ///
    /// <div class="warning">Beware of the body size!</div>
    #[inline]
    pub fn to_vec(mut self) -> Result<Vec<u8>> {
        let mut buf = Vec::new();
        self.read_to_end(&mut buf)?;
        Ok(buf)
    }

    /// Reads the full body into a string.
    ///
    /// <div class="warning">Beware of the body size!</div>
    #[inline]
    pub fn to_string(mut self) -> Result<String> {
        let mut buf = String::new();
        self.read_to_string(&mut buf)?;
        Ok(buf)
    }

    fn debug_fields<'a, 'b, 'c>(
        &'b self,
        s: &'c mut fmt::DebugStruct<'b, 'a>,
    ) -> &'c mut fmt::DebugStruct<'b, 'a> {
        match &self.0 {
            ReceivedBodyKind::Empty => s.field("content-length", &0),
            ReceivedBodyKind::Sized { total_len, .. } => s.field("content-length", total_len),
            ReceivedBodyKind::Chunked(_) => s.field("transfer-encoding", &"chunked"),
            #[cfg(feature = "flate2")]
            ReceivedBodyKind::DecodingDeflate(inner) => inner
                .get_ref()
                .debug_fields(s.field("content-encoding", &"deflate")),
            #[cfg(feature = "flate2")]
            ReceivedBodyKind::DecodingGzip(inner) => inner
                .get_ref()
                .debug_fields(s.field("content-encoding", &"gzip")),
        }
    }
}

impl Read for ReceivedBody {
    #[inline]
    fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        match &mut self.0 {
            ReceivedBodyKind::Empty => Ok(0),
            ReceivedBodyKind::Sized { content, total_len } => {
                if buf.is_empty() || content.limit() == 0 {
                    return Ok(0);
                }
                let read = content.read(buf)?;
                if read == 0 {
                    let consumed_len = *total_len - content.limit();
                    return Err(Error::new(ErrorKind::ConnectionAborted, format!("The body was expected to contain {total_len} bytes but we have been able to only read {consumed_len}")));
                }
                Ok(read)
            }
            ReceivedBodyKind::Chunked(inner) => inner.read(buf),
            #[cfg(feature = "flate2")]
            ReceivedBodyKind::DecodingDeflate(inner) => inner.read(buf),
            #[cfg(feature = "flate2")]
            ReceivedBodyKind::DecodingGzip(inner) => inner.read(buf),
        }
    }
}

impl BodySource for ReceivedBody {
    #[inline]
    fn framing(&self) -> BodyFraming<'_> {
        match &self.0 {
            ReceivedBodyKind::Empty => BodyFraming::Fixed(0),
            ReceivedBodyKind::Sized { content, .. } => BodyFraming::Fixed(content.limit()),
            _ => BodyFraming::Chunked {
                trailers: self.trailers(),
            },
        }
    }
}

impl fmt::Debug for ReceivedBody {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.debug_fields(&mut f.debug_struct("ReceivedBody"))
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::ReceivedBody;

    #[test]
    fn body_is_send_sync_and_static() {
        fn assert_send_sync_and_static<T: Send + Sync + 'static>() {}

        assert_send_sync_and_static::<ReceivedBody>();
    }
}
