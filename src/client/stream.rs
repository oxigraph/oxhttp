use crate::io::BUFFER_CAPACITY;
use std::io::{BufRead, BufReader, Read, Result};
use std::net::TcpStream;

#[cfg(feature = "native-tls")]
type TlsStream = native_tls::TlsStream<TcpStream>;

#[cfg(all(
    not(feature = "native-tls"),
    any(
        feature = "rustls-aws-lc-webpki",
        feature = "rustls-ring-webpki",
        feature = "rustls-aws-lc-native",
        feature = "rustls-ring-native"
    )
))]
type TlsStream = rustls::StreamOwned<rustls::ClientConnection, TcpStream>;

pub(super) enum ConnectionReader {
    // TcpStream lets BufReader read directly into uninitialized buffer space.
    Tcp(BufReader<TcpStream>),
    #[cfg(any(
        feature = "native-tls",
        feature = "rustls-aws-lc-webpki",
        feature = "rustls-ring-webpki",
        feature = "rustls-aws-lc-native",
        feature = "rustls-ring-native"
    ))]
    Tls(Box<BufReader<TlsStream>>),
}

impl ConnectionReader {
    pub(super) fn from_tcp(stream: TcpStream) -> Self {
        Self::Tcp(BufReader::with_capacity(BUFFER_CAPACITY, stream))
    }

    #[cfg(any(
        feature = "native-tls",
        feature = "rustls-aws-lc-webpki",
        feature = "rustls-ring-webpki",
        feature = "rustls-aws-lc-native",
        feature = "rustls-ring-native"
    ))]
    pub(super) fn from_tls(stream: TlsStream) -> Self {
        Self::Tls(Box::new(BufReader::with_capacity(BUFFER_CAPACITY, stream)))
    }
}

macro_rules! delegate_reader {
    ($receiver:expr, $method:ident $(, $arg:expr)*) => {
        match $receiver {
            ConnectionReader::Tcp(reader) => reader.$method($($arg),*),
            #[cfg(any(
                feature = "native-tls",
                feature = "rustls-aws-lc-webpki",
                feature = "rustls-ring-webpki",
                feature = "rustls-aws-lc-native",
                feature = "rustls-ring-native"
            ))]
            ConnectionReader::Tls(reader) => reader.$method($($arg),*),
        }
    };
}

impl Read for ConnectionReader {
    #[inline]
    fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        delegate_reader!(self, read, buf)
    }
}

impl BufRead for ConnectionReader {
    #[inline]
    fn fill_buf(&mut self) -> Result<&[u8]> {
        delegate_reader!(self, fill_buf)
    }

    #[inline]
    fn consume(&mut self, amount: usize) {
        delegate_reader!(self, consume, amount)
    }
}
