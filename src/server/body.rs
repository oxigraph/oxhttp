use super::stream::PendingContinue;
use crate::io::decoder::{
    read_fixed_body, transfer_framing, unique_header, ChunkedDecoder, TransferFraming,
};
use crate::model::header::CONTENT_ENCODING;
use crate::model::{BodyFraming, BodySource, HeaderMap, HeaderValue};
#[cfg(feature = "flate2")]
use flate2::read::{DeflateDecoder, GzDecoder};
use std::fmt;
use std::io::{BufRead, BufReader, Read, Result, Take, Write};
use std::mem::replace;
use std::net::TcpStream;
use std::sync::mpsc::{sync_channel, Receiver, SyncSender};
use std::sync::Arc;

/// A body received in an HTTP request.
///
/// It implements the [`Read`] API and is [`Send`], [`Sync`] and `'static`.
pub struct ReceivedRequestBody {
    kind: BodyKind,
    // Keep ConnectionWatch valid for as long as the request body owns the socket.
    writer: Arc<TcpStream>,
    return_reader: Option<SyncSender<BodyReader>>,
    pending_continue: Option<PendingContinue>,
}

enum BodyKind {
    Plain(BodyReader),
    #[cfg(feature = "flate2")]
    Deflate(DeflateDecoder<Box<BodyReader>>),
    #[cfg(feature = "flate2")]
    PendingGzip(Box<BodyReader>),
    #[cfg(feature = "flate2")]
    Gzip(GzDecoder<Box<BodyReader>>),
}

impl BodyKind {
    fn into_reader(self) -> BodyReader {
        match self {
            Self::Plain(reader) => reader,
            // Content decoders may buffer bytes already consumed by the framing reader.
            #[cfg(feature = "flate2")]
            Self::Deflate(decoder) => *decoder.into_inner(),
            #[cfg(feature = "flate2")]
            Self::PendingGzip(reader) => *reader,
            #[cfg(feature = "flate2")]
            Self::Gzip(decoder) => *decoder.into_inner(),
        }
    }
}

impl ReceivedRequestBody {
    pub(super) fn new(
        headers: &HeaderMap,
        reader: BufReader<TcpStream>,
        writer: Arc<TcpStream>,
    ) -> Result<Self> {
        // A bodyless request keeps the buffer for the next request.
        let reader = match transfer_framing(headers)?.unwrap_or(TransferFraming::Fixed(0)) {
            TransferFraming::Fixed(total_len) => BodyReader::Fixed {
                content: reader.take(total_len),
                total_len,
            },
            TransferFraming::Chunked => BodyReader::Chunked {
                reader,
                decoder: ChunkedDecoder::new(),
                read_failed: false,
            },
        };
        let content_encoding = unique_header(headers, &CONTENT_ENCODING)?;
        let kind = match content_encoding.map(HeaderValue::as_bytes) {
            // GzDecoder::new reads the header. Wait until the handler reads the body.
            #[cfg(feature = "flate2")]
            Some(b"gzip") => BodyKind::PendingGzip(Box::new(reader)),
            #[cfg(feature = "flate2")]
            Some(b"deflate") => BodyKind::Deflate(DeflateDecoder::new(Box::new(reader))),
            _ => BodyKind::Plain(reader),
        };
        Ok(Self {
            kind,
            writer,
            return_reader: None,
            pending_continue: None,
        })
    }

    pub(super) fn expect_continue(&mut self) -> Option<PendingContinue> {
        if self.reader().len() == Some(0) {
            return None;
        }
        let pending = PendingContinue::default();
        self.pending_continue = Some(pending.clone());
        Some(pending)
    }

    pub(super) fn return_reader_on_drop(&mut self) -> Receiver<BodyReader> {
        let (sender, receiver) = sync_channel(1);
        self.return_reader = Some(sender);
        receiver
    }

    fn reader(&self) -> &BodyReader {
        match &self.kind {
            BodyKind::Plain(reader) => reader,
            #[cfg(feature = "flate2")]
            BodyKind::Deflate(decoder) => decoder.get_ref(),
            #[cfg(feature = "flate2")]
            BodyKind::PendingGzip(reader) => reader,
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

impl Drop for ReceivedRequestBody {
    #[inline]
    fn drop(&mut self) {
        if let Some(sender) = self.return_reader.take() {
            let kind = replace(&mut self.kind, BodyKind::Plain(BodyReader::Empty));
            let _ = sender.try_send(kind.into_reader());
        }
    }
}

impl Read for ReceivedRequestBody {
    #[inline]
    fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if let Some(pending) = &self.pending_continue {
            // The final response waits for this initialization to finish or claims it first.
            pending.finish(|| (&*self.writer).write_all(b"HTTP/1.1 100 Continue\r\n\r\n"))?;
            self.pending_continue = None;
        }
        match &mut self.kind {
            BodyKind::Plain(reader) => reader.read(buf),
            #[cfg(feature = "flate2")]
            BodyKind::Deflate(decoder) => decoder.read(buf),
            #[cfg(feature = "flate2")]
            BodyKind::PendingGzip(_) => {
                let BodyKind::PendingGzip(reader) =
                    replace(&mut self.kind, BodyKind::Plain(BodyReader::Empty))
                else {
                    unreachable!()
                };
                let mut decoder = GzDecoder::new(reader);
                let result = decoder.read(buf);
                self.kind = BodyKind::Gzip(decoder);
                result
            }
            #[cfg(feature = "flate2")]
            BodyKind::Gzip(decoder) => decoder.read(buf),
        }
    }
}

impl BodySource for ReceivedRequestBody {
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

impl fmt::Debug for ReceivedRequestBody {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut debug = f.debug_struct("ReceivedRequestBody");
        self.reader().debug_fields(&mut debug);
        #[cfg(feature = "flate2")]
        match &self.kind {
            BodyKind::Plain(_) => {}
            BodyKind::Deflate(_) => {
                debug.field("content-encoding", &"deflate");
            }
            BodyKind::PendingGzip(_) | BodyKind::Gzip(_) => {
                debug.field("content-encoding", &"gzip");
            }
        }
        debug.finish()
    }
}

/// Reads the wire body up to its HTTP message boundary.
pub(super) enum BodyReader {
    Empty,
    Fixed {
        content: Take<BufReader<TcpStream>>,
        total_len: u64,
    },
    Chunked {
        reader: BufReader<TcpStream>,
        decoder: ChunkedDecoder,
        read_failed: bool,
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

    pub(super) fn into_drained_reader(self) -> Option<BufReader<TcpStream>> {
        match self {
            Self::Empty => None,
            Self::Fixed { content, .. } => {
                let remaining = usize::try_from(content.limit()).ok()?;
                let mut reader = content.into_inner();
                if reader.buffer().len() < remaining {
                    return None;
                }
                reader.consume(remaining);
                Some(reader)
            }
            Self::Chunked {
                mut reader,
                mut decoder,
                read_failed,
            } => {
                if read_failed {
                    return None;
                }
                let mut buffered = reader.buffer();
                let len = buffered.len();
                let mut discard = [0; 4096];
                while decoder.read(&mut buffered, &mut discard).ok()? != 0 {}
                let consumed = len - buffered.len();
                reader.consume(consumed);
                Some(reader)
            }
        }
    }
}

impl Read for BodyReader {
    #[inline]
    fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        match self {
            Self::Empty => Ok(0),
            Self::Fixed { content, total_len } => read_fixed_body(content, *total_len, buf),
            Self::Chunked {
                reader,
                decoder,
                read_failed,
            } => {
                let result = decoder.read(reader, buf);
                // A failed read may have consumed part of the framing.
                *read_failed |= result.is_err();
                result
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::ReceivedRequestBody;

    #[test]
    fn body_is_send_sync_and_static() {
        fn assert_send_sync_and_static<T: Send + Sync + 'static>() {}

        assert_send_sync_and_static::<ReceivedRequestBody>();
    }
}
