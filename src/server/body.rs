use crate::io::content_encoding::DecodedBody;
use crate::io::decoder::{read_fixed_body, transfer_framing, ChunkedDecoder, TransferFraming};
use crate::model::{BodyFraming, BodySource, HeaderMap};
use std::fmt;
use std::io::{BufRead, BufReader, Error, Read, Result, Take, Write};
use std::net::TcpStream;
use std::sync::mpsc::{sync_channel, Receiver, SyncSender};
use std::sync::{Arc, OnceLock};

/// A body received in an HTTP request.
///
/// It implements the [`Read`] API and is [`Send`], [`Sync`] and `'static`.
pub struct ReceivedRequestBody {
    body: DecodedBody<BodyReader>,
    // Keep ConnectionWatch valid for as long as the request body owns the socket.
    writer: Arc<TcpStream>,
    return_reader: Option<SyncSender<BodyReader>>,
    pending_continue: Option<PendingContinue>,
}

impl ReceivedRequestBody {
    pub(super) fn new(
        headers: &mut HeaderMap,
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
        Ok(Self {
            body: DecodedBody::new(reader, Some(headers))?,
            writer,
            return_reader: None,
            pending_continue: None,
        })
    }

    pub(super) fn expect_continue(&mut self) -> Option<PendingContinue> {
        if self.body.reader().len() == Some(0) {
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

    /// The number of bytes in the body (if known).
    #[allow(clippy::len_without_is_empty)]
    #[inline]
    pub fn len(&self) -> Option<u64> {
        if self.body.is_encoded() {
            None
        } else {
            self.body.reader().len()
        }
    }

    /// Returns the chunked transfer encoding trailers once they have been received.
    /// You should fully consume the body before attempting to fetch them.
    #[inline]
    pub fn trailers(&self) -> Option<&HeaderMap> {
        self.body.reader().trailers()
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
            if let Some(reader) = self.body.take_reader() {
                let _ = sender.try_send(reader);
            }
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
            pending.send(&self.writer)?;
            self.pending_continue = None;
        }
        self.body.read(buf)
    }
}

impl BodySource for ReceivedRequestBody {
    #[inline]
    fn framing(&self) -> BodyFraming<'_> {
        if self.body.is_encoded() {
            BodyFraming::Chunked {
                trailers: self.trailers(),
            }
        } else {
            self.body.reader().framing()
        }
    }
}

impl fmt::Debug for ReceivedRequestBody {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut debug = f.debug_struct("ReceivedRequestBody");
        self.body.reader().debug_fields(&mut debug);
        self.body.debug_fields(&mut debug);
        debug.finish()
    }
}

/// Reads the wire body up to its HTTP message boundary.
pub(super) enum BodyReader {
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
            Self::Fixed { total_len, .. } => Some(*total_len),
            Self::Chunked { .. } => None,
        }
    }

    #[inline]
    fn trailers(&self) -> Option<&HeaderMap> {
        match self {
            Self::Fixed { .. } => None,
            Self::Chunked { decoder, .. } => decoder.trailers(),
        }
    }

    #[inline]
    fn framing(&self) -> BodyFraming<'_> {
        match self {
            Self::Fixed { content, .. } => BodyFraming::Fixed(content.limit()),
            Self::Chunked { decoder, .. } => BodyFraming::Chunked {
                trailers: decoder.trailers(),
            },
        }
    }

    #[inline]
    fn debug_fields(&self, debug: &mut fmt::DebugStruct<'_, '_>) {
        match self {
            Self::Fixed { total_len, .. } => debug.field("content-length", total_len),
            Self::Chunked { .. } => debug.field("transfer-encoding", &"chunked"),
        };
    }

    pub(super) fn into_drained_reader(self) -> Option<BufReader<TcpStream>> {
        match self {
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


/// Shared by the request body and the connection until the final response starts.
#[derive(Clone, Default)]
pub(super) struct PendingContinue(Arc<OnceLock<Result<()>>>);

impl PendingContinue {
    fn send(&self, mut stream: &TcpStream) -> Result<()> {
        self.0
            .get_or_init(|| stream.write_all(b"HTTP/1.1 100 Continue\r\n\r\n"))
            .as_ref()
            .copied()
            .map_err(|error| {
                error.raw_os_error().map_or_else(
                    || Error::new(error.kind(), error.to_string()),
                    Error::from_raw_os_error,
                )
            })
    }

    pub(super) fn before_response(mut self, stream: &TcpStream) -> Result<()> {
        // The last remaining owner can skip the interim response if no body read tried to send it.
        if Arc::get_mut(&mut self.0).is_some_and(|state| state.get().is_none()) {
            return Ok(());
        }
        self.send(stream)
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
