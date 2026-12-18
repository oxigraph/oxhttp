use super::stream::ConnectionReader;
use crate::io::decoder::{
    read_fixed_body, transfer_framing, unique_header, ChunkedDecoder, TransferFraming,
};
use crate::model::header::CONTENT_ENCODING;
use crate::model::{BodyFraming, BodySource, HeaderMap, HeaderValue};
#[cfg(feature = "flate2")]
use flate2::read::{DeflateDecoder, GzDecoder};
use std::fmt;
use std::io::{Read, Result, Take};

/// A body received in an HTTP response.
///
/// It implements the [`Read`] API and is [`Send`], [`Sync`] and `'static`.
pub struct ReceivedResponseBody {
    kind: BodyKind,
}

enum BodyKind {
    Plain(BodyReader),
    #[cfg(feature = "flate2")]
    Deflate(DeflateDecoder<Box<BodyReader>>),
    #[cfg(feature = "flate2")]
    Gzip(GzDecoder<Box<BodyReader>>),
}

impl ReceivedResponseBody {
    pub(super) fn new(headers: &HeaderMap, reader: ConnectionReader) -> Result<Self> {
        let reader = match transfer_framing(headers)? {
            Some(TransferFraming::Fixed(total_len)) => BodyReader::Fixed {
                content: reader.take(total_len),
                total_len,
            },
            Some(TransferFraming::Chunked) => BodyReader::Chunked {
                reader,
                decoder: ChunkedDecoder::new(),
            },
            None => BodyReader::Empty,
        };
        let content_encoding = unique_header(headers, &CONTENT_ENCODING)?;
        let kind = match content_encoding.map(HeaderValue::as_bytes) {
            #[cfg(feature = "flate2")]
            Some(b"gzip") => BodyKind::Gzip(GzDecoder::new(Box::new(reader))),
            #[cfg(feature = "flate2")]
            Some(b"deflate") => BodyKind::Deflate(DeflateDecoder::new(Box::new(reader))),
            _ => BodyKind::Plain(reader),
        };
        Ok(Self { kind })
    }

    fn reader(&self) -> &BodyReader {
        match &self.kind {
            BodyKind::Plain(reader) => reader,
            #[cfg(feature = "flate2")]
            BodyKind::Deflate(decoder) => decoder.get_ref(),
            #[cfg(feature = "flate2")]
            BodyKind::Gzip(decoder) => decoder.get_ref(),
        }
    }

    /// The number of bytes in the body (if known).
    #[allow(clippy::len_without_is_empty)]
    #[inline]
    pub fn len(&self) -> Option<u64> {
        match &self.kind {
            BodyKind::Plain(reader) => reader.len(),
            #[cfg(feature = "flate2")]
            _ => None,
        }
    }

    /// Returns the chunked transfer encoding trailers once they have been received.
    /// You should fully consume the body before attempting to fetch them.
    #[inline]
    pub fn trailers(&self) -> Option<&HeaderMap> {
        self.reader().trailers()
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
}

impl Read for ReceivedResponseBody {
    #[inline]
    fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        match &mut self.kind {
            BodyKind::Plain(reader) => reader.read(buf),
            #[cfg(feature = "flate2")]
            BodyKind::Deflate(decoder) => decoder.read(buf),
            #[cfg(feature = "flate2")]
            BodyKind::Gzip(decoder) => decoder.read(buf),
        }
    }
}

impl BodySource for ReceivedResponseBody {
    #[inline]
    fn framing(&self) -> BodyFraming<'_> {
        match &self.kind {
            BodyKind::Plain(reader) => reader.framing(),
            #[cfg(feature = "flate2")]
            _ => BodyFraming::Chunked {
                trailers: self.trailers(),
            },
        }
    }
}

impl fmt::Debug for ReceivedResponseBody {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut debug = f.debug_struct("ReceivedResponseBody");
        self.reader().debug_fields(&mut debug);
        #[cfg(feature = "flate2")]
        match &self.kind {
            BodyKind::Plain(_) => {}
            BodyKind::Deflate(_) => {
                debug.field("content-encoding", &"deflate");
            }
            BodyKind::Gzip(_) => {
                debug.field("content-encoding", &"gzip");
            }
        }
        debug.finish()
    }
}

/// Reads the wire body up to its HTTP message boundary.
enum BodyReader {
    Empty,
    Fixed {
        content: Take<ConnectionReader>,
        total_len: u64,
    },
    Chunked {
        reader: ConnectionReader,
        decoder: ChunkedDecoder,
    },
}

impl BodyReader {
    #[inline]
    fn len(&self) -> Option<u64> {
        match self {
            Self::Empty => Some(0),
            Self::Fixed { total_len, .. } => Some(*total_len),
            Self::Chunked { .. } => None,
        }
    }

    #[inline]
    fn trailers(&self) -> Option<&HeaderMap> {
        match self {
            Self::Empty | Self::Fixed { .. } => None,
            Self::Chunked { decoder, .. } => decoder.trailers(),
        }
    }

    #[inline]
    fn framing(&self) -> BodyFraming<'_> {
        match self {
            Self::Empty => BodyFraming::Fixed(0),
            Self::Fixed { content, .. } => BodyFraming::Fixed(content.limit()),
            Self::Chunked { decoder, .. } => BodyFraming::Chunked {
                trailers: decoder.trailers(),
            },
        }
    }

    #[inline]
    fn debug_fields(&self, debug: &mut fmt::DebugStruct<'_, '_>) {
        match self {
            Self::Empty => debug.field("content-length", &0),
            Self::Fixed { total_len, .. } => debug.field("content-length", total_len),
            Self::Chunked { .. } => debug.field("transfer-encoding", &"chunked"),
        };
    }
}

impl Read for BodyReader {
    #[inline]
    fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        match self {
            Self::Empty => Ok(0),
            Self::Fixed { content, total_len } => read_fixed_body(content, *total_len, buf),
            Self::Chunked { reader, decoder } => decoder.read(reader, buf),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::ReceivedResponseBody;

    #[test]
    fn body_is_send_sync_and_static() {
        fn assert_send_sync_and_static<T: Send + Sync + 'static>() {}

        assert_send_sync_and_static::<ReceivedResponseBody>();
    }
}
