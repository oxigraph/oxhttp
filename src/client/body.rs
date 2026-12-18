use super::pool::Lease;
use crate::io::decoder::{
    read_fixed_body, transfer_framing, unique_header, ChunkedDecoder, TransferFraming,
};
use crate::model::header::CONTENT_ENCODING;
use crate::model::{BodyFraming, BodySource, HeaderMap, HeaderValue};
#[cfg(feature = "flate2")]
use flate2::read::{DeflateDecoder, GzDecoder};
use std::fmt;
use std::io::{BufRead, Read, Result};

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
    pub(super) fn new(
        headers: &HeaderMap,
        lease: Lease,
        bodyless: bool,
        reusable: bool,
    ) -> Result<Self> {
        let framing = if bodyless {
            Framing::Fixed {
                total: 0,
                remaining: 0,
            }
        } else {
            match transfer_framing(headers)? {
                Some(TransferFraming::Fixed(total)) => Framing::Fixed {
                    total,
                    remaining: total,
                },
                Some(TransferFraming::Chunked) => Framing::Chunked(ChunkedDecoder::new()),
                None => Framing::UntilClose,
            }
        };
        let mut reader = BodyReader {
            lease,
            framing,
            reusable,
        };
        if reader.len() == Some(0) {
            reader.lease.finish(reusable);
        }
        if bodyless {
            return Ok(Self {
                kind: BodyKind::Plain(reader),
            });
        }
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
struct BodyReader {
    lease: Lease,
    framing: Framing,
    reusable: bool,
}

enum Framing {
    Fixed { total: u64, remaining: u64 },
    Chunked(ChunkedDecoder),
    UntilClose,
}

impl BodyReader {
    fn len(&self) -> Option<u64> {
        match self.framing {
            Framing::Fixed { total, .. } => Some(total),
            _ => None,
        }
    }

    fn trailers(&self) -> Option<&HeaderMap> {
        match &self.framing {
            Framing::Chunked(decoder) => decoder.trailers(),
            _ => None,
        }
    }

    fn framing(&self) -> BodyFraming<'_> {
        match self.framing {
            Framing::Fixed { remaining, .. } => BodyFraming::Fixed(remaining),
            _ => BodyFraming::Chunked {
                trailers: self.trailers(),
            },
        }
    }

    fn debug_fields(&self, debug: &mut fmt::DebugStruct<'_, '_>) {
        match self.framing {
            Framing::Fixed { total, .. } => debug.field("content-length", &total),
            Framing::Chunked(_) => debug.field("transfer-encoding", &"chunked"),
            Framing::UntilClose => debug,
        };
    }
}

impl Read for BodyReader {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        let Some(reader) = self.lease.reader_mut() else {
            return Ok(0);
        };
        let (result, complete) = match &mut self.framing {
            Framing::Fixed { total, remaining } => {
                let mut limited = reader.take(*remaining);
                let result = read_fixed_body(&mut limited, *total, buf);
                *remaining = limited.limit();
                (result, *remaining == 0)
            }
            Framing::Chunked(decoder) => {
                let result = decoder.read(reader, buf);
                (result, decoder.trailers().is_some())
            }
            Framing::UntilClose => {
                let result = reader.read(buf);
                (result, false)
            }
        };
        if result
            .as_ref()
            .is_err_and(|error| error.kind() == std::io::ErrorKind::Interrupted)
        {
            if matches!(self.framing, Framing::Chunked(_)) {
                // A framing read may have consumed data before the interruption.
                self.lease.finish(false);
                return Err(std::io::ErrorKind::ConnectionAborted.into());
            }
            return result;
        }
        if result.is_err() || complete || matches!(result, Ok(0)) && !buf.is_empty() {
            self.lease.finish(complete && self.reusable);
        }
        result
    }
}

impl Drop for BodyReader {
    fn drop(&mut self) {
        if !self.reusable {
            return;
        }
        let Some(reader) = self.lease.reader_mut() else {
            return;
        };
        // Drain only buffered bytes. In particular, never wait on a dropped body.
        let mut buffered = reader.buffer();
        let drained = match &mut self.framing {
            Framing::Fixed { remaining, .. } => *remaining == buffered.len() as u64,
            Framing::Chunked(decoder) => {
                let mut discard = [0; 4096];
                loop {
                    match decoder.read(&mut buffered, &mut discard) {
                        Ok(0) => break buffered.is_empty(),
                        Ok(_) => {}
                        Err(_) => break false,
                    }
                }
            }
            Framing::UntilClose => false,
        };
        if drained {
            reader.consume(reader.buffer().len());
            self.lease.finish(true);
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
