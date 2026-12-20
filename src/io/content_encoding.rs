#[cfg(feature = "flate2")]
use crate::model::header::{CONTENT_ENCODING, CONTENT_LENGTH};
use crate::model::HeaderMap;
#[cfg(feature = "flate2")]
use crate::utils::invalid_data_error;
#[cfg(feature = "flate2")]
use flate2::bufread::{MultiGzDecoder, ZlibDecoder};
use std::fmt;
#[cfg(feature = "flate2")]
use std::io::{BufRead, BufReader};
use std::io::{Read, Result};

/// Decodes content from a reader that stops at the HTTP message boundary.
pub(crate) struct DecodedBody<R> {
    kind: Option<BodyKind<R>>,
    #[cfg(feature = "flate2")]
    pending: Vec<ContentCoding>,
}

enum BodyKind<R> {
    Plain(R),
    #[cfg(feature = "flate2")]
    Deflate(ZlibDecoder<BufReader<Box<BodyKind<R>>>>),
    #[cfg(feature = "flate2")]
    Gzip(MultiGzDecoder<BufReader<Box<BodyKind<R>>>>),
}

impl<R: Read> DecodedBody<R> {
    pub(crate) fn new(reader: R, headers: Option<&mut HeaderMap>) -> Result<Self> {
        #[cfg(not(feature = "flate2"))]
        let _ = headers;
        #[cfg(feature = "flate2")]
        let pending = if let Some(headers) = headers {
            let codings = ContentCoding::from_headers(headers)?;
            if !codings.is_empty() {
                headers.remove(CONTENT_ENCODING);
                headers.remove(CONTENT_LENGTH);
            }
            codings
        } else {
            Vec::new()
        };
        Ok(Self {
            kind: Some(BodyKind::Plain(reader)),
            #[cfg(feature = "flate2")]
            pending,
        })
    }

    #[inline]
    pub(crate) fn reader(&self) -> &R {
        self.kind.as_ref().unwrap().reader()
    }

    #[cfg(feature = "server")]
    #[inline]
    pub(crate) fn take_reader(&mut self) -> Option<R> {
        self.kind.take().map(BodyKind::into_reader)
    }

    #[inline]
    pub(crate) fn is_encoded(&self) -> bool {
        self.coding().is_some()
    }

    #[inline]
    pub(crate) fn debug_fields(&self, debug: &mut fmt::DebugStruct<'_, '_>) {
        if let Some(coding) = self.coding() {
            debug.field("content-encoding", &coding);
        }
    }

    #[inline]
    fn coding(&self) -> Option<&'static str> {
        #[cfg(feature = "flate2")]
        {
            self.pending
                .first()
                .copied()
                .or_else(|| self.kind.as_ref()?.coding())
                .map(|coding| match coding {
                    ContentCoding::Deflate => "deflate",
                    ContentCoding::Gzip => "gzip",
                })
        }
        #[cfg(not(feature = "flate2"))]
        {
            None
        }
    }
}

impl<R: Read> Read for DecodedBody<R> {
    #[inline]
    fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        #[cfg(feature = "flate2")]
        if !self.pending.is_empty() {
            // Gzip construction reads the header. Defer that I/O to the first body read.
            let mut kind = self.kind.take().unwrap();
            for coding in self.pending.drain(..).rev() {
                let input = BufReader::new(Box::new(kind));
                kind = match coding {
                    ContentCoding::Deflate => BodyKind::Deflate(ZlibDecoder::new(input)),
                    ContentCoding::Gzip => BodyKind::Gzip(MultiGzDecoder::new(input)),
                };
            }
            self.kind = Some(kind);
        }
        self.kind.as_mut().unwrap().read(buf)
    }
}

#[cfg(feature = "flate2")]
#[derive(Clone, Copy)]
enum ContentCoding {
    Deflate,
    Gzip,
}

#[cfg(feature = "flate2")]
impl ContentCoding {
    fn from_headers(headers: &HeaderMap) -> Result<Vec<Self>> {
        // Each decoder reads from the next one, so bound the call stack.
        const MAX_CODINGS: usize = 32;
        let mut codings = Vec::new();
        for value in headers.get_all(CONTENT_ENCODING) {
            let Ok(value) = value.to_str() else {
                return Ok(Vec::new());
            };
            for coding in value.split(',') {
                let coding = coding.trim_matches(&[' ', '\t'][..]);
                if coding.is_empty() {
                    continue;
                }
                let coding = if coding.eq_ignore_ascii_case("gzip")
                    || coding.eq_ignore_ascii_case("x-gzip")
                {
                    Self::Gzip
                } else if coding.eq_ignore_ascii_case("deflate") {
                    Self::Deflate
                } else {
                    // Leave the entire representation encoded if any coding is unsupported.
                    return Ok(Vec::new());
                };
                codings.push(coding);
                if codings.len() > MAX_CODINGS {
                    return Err(invalid_data_error("Too many content codings"));
                }
            }
        }
        Ok(codings)
    }
}

impl<R: Read> BodyKind<R> {
    #[inline]
    fn reader(&self) -> &R {
        match self {
            Self::Plain(reader) => reader,
            #[cfg(feature = "flate2")]
            Self::Deflate(decoder) => decoder.get_ref().get_ref().reader(),
            #[cfg(feature = "flate2")]
            Self::Gzip(decoder) => decoder.get_ref().get_ref().reader(),
        }
    }

    #[cfg(feature = "server")]
    #[inline]
    fn into_reader(self) -> R {
        match self {
            Self::Plain(reader) => reader,
            // Decoder buffers only contain bytes already consumed by the framing reader.
            #[cfg(feature = "flate2")]
            Self::Deflate(decoder) => decoder.into_inner().into_inner().into_reader(),
            #[cfg(feature = "flate2")]
            Self::Gzip(decoder) => decoder.into_inner().into_inner().into_reader(),
        }
    }

    #[cfg(feature = "flate2")]
    #[inline]
    fn coding(&self) -> Option<ContentCoding> {
        match self {
            Self::Plain(_) => None,
            Self::Deflate(_) => Some(ContentCoding::Deflate),
            Self::Gzip(_) => Some(ContentCoding::Gzip),
        }
    }
}

impl<R: Read> Read for BodyKind<R> {
    #[inline]
    fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        match self {
            Self::Plain(reader) => reader.read(buf),
            #[cfg(feature = "flate2")]
            Self::Deflate(decoder) => {
                let read = decoder.read(buf)?;
                // The zlib stream can end before the HTTP body or an inner coding.
                if read == 0 && !decoder.get_mut().fill_buf()?.is_empty() {
                    return Err(invalid_data_error("Extra data after the zlib stream"));
                }
                Ok(read)
            }
            #[cfg(feature = "flate2")]
            // MultiGzDecoder checks its input for EOF after the final member.
            Self::Gzip(decoder) => decoder.read(buf),
        }
    }
}
