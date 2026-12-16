use super::{ChunkedDecoder, ConnectionReader};
use crate::model::{BodyFraming, BodySource, HeaderMap};
#[cfg(feature = "flate2")]
use flate2::read::{DeflateDecoder, GzDecoder};
use std::fmt;
#[cfg(feature = "server")]
use std::io::BufRead;
use std::io::{Error, ErrorKind, Read, Result, Take};
#[cfg(any(feature = "server", feature = "flate2"))]
use std::mem::replace;
#[cfg(feature = "server")]
use std::sync::mpsc::{sync_channel, Receiver, SyncSender};

/// A body returned by the library in a client response or a server request.
///
/// It implements the [`Read`] API and is [`Send`], [`Sync`] and `'static`.
pub struct ReceivedBody {
    kind: ReceivedBodyKind,
    #[cfg(feature = "server")]
    return_reader: Option<SyncSender<ReceivedBodyReader>>,
}

enum ReceivedBodyKind {
    Plain(ReceivedBodyReader),
    #[cfg(feature = "flate2")]
    Deflate(DeflateDecoder<Box<ReceivedBodyReader>>),
    #[cfg(feature = "flate2")]
    PendingGzip(Box<ReceivedBodyReader>),
    #[cfg(feature = "flate2")]
    Gzip(GzDecoder<Box<ReceivedBodyReader>>),
}

#[cfg(feature = "server")]
impl ReceivedBodyKind {
    fn into_reader(self) -> ReceivedBodyReader {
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

impl ReceivedBody {
    fn new(kind: ReceivedBodyKind) -> Self {
        Self {
            kind,
            #[cfg(feature = "server")]
            return_reader: None,
        }
    }

    pub(super) fn plain(reader: ReceivedBodyReader) -> Self {
        Self::new(ReceivedBodyKind::Plain(reader))
    }

    #[cfg(feature = "flate2")]
    pub(super) fn gzip(reader: ReceivedBodyReader, is_request: bool) -> Self {
        // GzDecoder::new reads the gzip header. Let request handlers decide
        // whether to read the upload before attempting to decode it.
        let reader = Box::new(reader);
        if is_request {
            Self::new(ReceivedBodyKind::PendingGzip(reader))
        } else {
            Self::new(ReceivedBodyKind::Gzip(GzDecoder::new(reader)))
        }
    }

    #[cfg(feature = "flate2")]
    pub(super) fn deflate(reader: ReceivedBodyReader) -> Self {
        Self::new(ReceivedBodyKind::Deflate(DeflateDecoder::new(Box::new(
            reader,
        ))))
    }

    #[cfg(feature = "server")]
    pub(crate) fn return_reader_on_drop(&mut self) -> Receiver<ReceivedBodyReader> {
        let (sender, receiver) = sync_channel(1);
        self.return_reader = Some(sender);
        receiver
    }

    fn reader(&self) -> &ReceivedBodyReader {
        match &self.kind {
            ReceivedBodyKind::Plain(reader) => reader,
            #[cfg(feature = "flate2")]
            ReceivedBodyKind::Deflate(decoder) => decoder.get_ref(),
            #[cfg(feature = "flate2")]
            ReceivedBodyKind::PendingGzip(reader) => reader,
            #[cfg(feature = "flate2")]
            ReceivedBodyKind::Gzip(decoder) => decoder.get_ref(),
        }
    }

    /// The number of bytes in the body (if known).
    #[allow(clippy::len_without_is_empty)]
    #[inline]
    pub fn len(&self) -> Option<u64> {
        match &self.kind {
            ReceivedBodyKind::Plain(reader) => reader.len(),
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

#[cfg(feature = "server")]
impl Drop for ReceivedBody {
    fn drop(&mut self) {
        if let Some(sender) = self.return_reader.take() {
            let kind = replace(
                &mut self.kind,
                ReceivedBodyKind::Plain(ReceivedBodyReader::Empty),
            );
            let _ = sender.try_send(kind.into_reader());
        }
    }
}

impl Read for ReceivedBody {
    #[inline]
    fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        match &mut self.kind {
            ReceivedBodyKind::Plain(reader) => reader.read(buf),
            #[cfg(feature = "flate2")]
            ReceivedBodyKind::Deflate(decoder) => decoder.read(buf),
            #[cfg(feature = "flate2")]
            ReceivedBodyKind::PendingGzip(_) if buf.is_empty() => Ok(0),
            #[cfg(feature = "flate2")]
            ReceivedBodyKind::PendingGzip(_) => {
                let ReceivedBodyKind::PendingGzip(reader) = replace(
                    &mut self.kind,
                    ReceivedBodyKind::Plain(ReceivedBodyReader::Empty),
                ) else {
                    unreachable!()
                };
                let mut decoder = GzDecoder::new(reader);
                let result = decoder.read(buf);
                self.kind = ReceivedBodyKind::Gzip(decoder);
                result
            }
            #[cfg(feature = "flate2")]
            ReceivedBodyKind::Gzip(decoder) => decoder.read(buf),
        }
    }
}

impl BodySource for ReceivedBody {
    #[inline]
    fn framing(&self) -> BodyFraming<'_> {
        match &self.kind {
            ReceivedBodyKind::Plain(reader) => reader.framing(),
            #[cfg(feature = "flate2")]
            _ => BodyFraming::Chunked {
                trailers: self.trailers(),
            },
        }
    }
}

impl fmt::Debug for ReceivedBody {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut debug = f.debug_struct("ReceivedBody");
        self.reader().debug_fields(&mut debug);
        #[cfg(feature = "flate2")]
        match &self.kind {
            ReceivedBodyKind::Plain(_) => {}
            ReceivedBodyKind::Deflate(_) => {
                debug.field("content-encoding", &"deflate");
            }
            ReceivedBodyKind::PendingGzip(_) | ReceivedBodyKind::Gzip(_) => {
                debug.field("content-encoding", &"gzip");
            }
        }
        debug.finish()
    }
}

/// Reads the wire body up to its HTTP message boundary.
pub(crate) enum ReceivedBodyReader {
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

impl ReceivedBodyReader {
    pub(super) fn fixed(reader: ConnectionReader, len: u64) -> Self {
        Self::Fixed {
            content: reader.take(len),
            total_len: len,
        }
    }

    pub(super) fn chunked(reader: ConnectionReader) -> Self {
        Self::Chunked {
            reader,
            decoder: ChunkedDecoder::new(),
        }
    }

    fn len(&self) -> Option<u64> {
        match self {
            Self::Empty => Some(0),
            Self::Fixed { total_len, .. } => Some(*total_len),
            Self::Chunked { .. } => None,
        }
    }

    fn trailers(&self) -> Option<&HeaderMap> {
        match self {
            Self::Empty | Self::Fixed { .. } => None,
            Self::Chunked { decoder, .. } => decoder.trailers(),
        }
    }

    fn framing(&self) -> BodyFraming<'_> {
        match self {
            Self::Empty => BodyFraming::Fixed(0),
            Self::Fixed { content, .. } => BodyFraming::Fixed(content.limit()),
            Self::Chunked { decoder, .. } => BodyFraming::Chunked {
                trailers: decoder.trailers(),
            },
        }
    }

    fn debug_fields(&self, debug: &mut fmt::DebugStruct<'_, '_>) {
        match self {
            Self::Empty => debug.field("content-length", &0),
            Self::Fixed { total_len, .. } => debug.field("content-length", total_len),
            Self::Chunked { .. } => debug.field("transfer-encoding", &"chunked"),
        };
    }

    #[cfg(feature = "server")]
    pub(crate) fn into_drained_reader(self) -> Option<ConnectionReader> {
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
            } => {
                if decoder.read_failed {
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

impl Read for ReceivedBodyReader {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        match self {
            Self::Empty => Ok(0),
            Self::Fixed { content, total_len } => {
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
            Self::Chunked { reader, decoder } => decoder.read(reader, buf),
        }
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
