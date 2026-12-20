use crate::model::HeaderMap;
use std::io::{Cursor, Empty, Read};

/// A body supplied to the library as a client request or a server response.
///
/// Byte slices, byte cursors, and [`std::io::Empty`](Empty) provide fixed-length bodies.
pub trait BodySource: Read {
    /// Returns the framing for this body.
    ///
    /// The framing variant must stay the same throughout encoding. For a chunked
    /// body, the encoder calls this method again after EOF to obtain the trailers.
    fn framing(&self) -> BodyFraming<'_>;
}

/// The HTTP framing for an incoming body.
#[derive(Clone, Copy, Debug)]
pub enum BodyFraming<'a> {
    /// A body with exactly this many bytes remaining.
    Fixed(u64),
    /// A body streamed using chunked transfer encoding.
    Chunked {
        /// The trailers to serialize after the last chunk, if any.
        ///
        /// Supply fields whose definitions permit trailers. Fields available before
        /// the body is sent are announced automatically. Use the `Trailer` header
        /// to declare extension fields that become available only at EOF.
        trailers: Option<&'a HeaderMap>,
    },
}

impl BodySource for &[u8] {
    #[inline]
    fn framing(&self) -> BodyFraming<'_> {
        BodyFraming::Fixed(self.len().try_into().unwrap())
    }
}

impl<T: AsRef<[u8]>> BodySource for Cursor<T> {
    #[inline]
    fn framing(&self) -> BodyFraming<'_> {
        let len = u64::try_from(self.get_ref().as_ref().len()).unwrap();
        BodyFraming::Fixed(len.saturating_sub(self.position()))
    }
}

impl BodySource for Empty {
    #[inline]
    fn framing(&self) -> BodyFraming<'_> {
        BodyFraming::Fixed(0)
    }
}

impl<R: BodySource + ?Sized> BodySource for &mut R {
    #[inline]
    fn framing(&self) -> BodyFraming<'_> {
        (**self).framing()
    }
}

impl<T: BodySource + ?Sized> BodySource for Box<T> {
    #[inline]
    fn framing(&self) -> BodyFraming<'_> {
        (**self).framing()
    }
}
