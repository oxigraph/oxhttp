use super::BUFFER_CAPACITY;
use std::io::{BufRead, BufReader, Read, Result};
use std::net::TcpStream;
#[cfg(feature = "server")]
use std::sync::Arc;

#[cfg(all(feature = "client", feature = "native-tls"))]
type TlsStream = native_tls::TlsStream<TcpStream>;

#[cfg(all(
    feature = "client",
    not(feature = "native-tls"),
    any(
        feature = "rustls-aws-lc-webpki",
        feature = "rustls-ring-webpki",
        feature = "rustls-aws-lc-native",
        feature = "rustls-ring-native"
    )
))]
type TlsStream = rustls::StreamOwned<rustls::ClientConnection, TcpStream>;

pub(crate) enum ConnectionReader {
    Tcp {
        // TcpStream lets BufReader read directly into uninitialized buffer space.
        reader: BufReader<TcpStream>,
        // A retained request body keeps the watch's socket handle alive.
        #[cfg(feature = "server")]
        _watch_stream: Option<Arc<TcpStream>>,
    },
    #[cfg(all(
        feature = "client",
        any(
            feature = "native-tls",
            feature = "rustls-aws-lc-webpki",
            feature = "rustls-ring-webpki",
            feature = "rustls-aws-lc-native",
            feature = "rustls-ring-native"
        )
    ))]
    Tls(Box<BufReader<TlsStream>>),
}

impl ConnectionReader {
    pub(crate) fn from_tcp(
        stream: TcpStream,
        #[cfg(feature = "server")] watch_stream: Option<Arc<TcpStream>>,
    ) -> Self {
        Self::Tcp {
            reader: BufReader::with_capacity(BUFFER_CAPACITY, stream),
            #[cfg(feature = "server")]
            _watch_stream: watch_stream,
        }
    }

    #[cfg(all(
        feature = "client",
        any(
            feature = "native-tls",
            feature = "rustls-aws-lc-webpki",
            feature = "rustls-ring-webpki",
            feature = "rustls-aws-lc-native",
            feature = "rustls-ring-native"
        )
    ))]
    pub(crate) fn from_tls(stream: TlsStream) -> Self {
        Self::Tls(Box::new(BufReader::with_capacity(BUFFER_CAPACITY, stream)))
    }
}

macro_rules! delegate_reader {
    ($receiver:expr, $method:ident $(, $arg:expr)*) => {
        match $receiver {
            ConnectionReader::Tcp { reader, .. } => reader.$method($($arg),*),
            #[cfg(all(
                feature = "client",
                any(
                    feature = "native-tls",
                    feature = "rustls-aws-lc-webpki",
                    feature = "rustls-ring-webpki",
                    feature = "rustls-aws-lc-native",
                    feature = "rustls-ring-native"
                )
            ))]
            ConnectionReader::Tls(reader) => reader.$method($($arg),*),
        }
    };
}

#[cfg(feature = "server")]
impl ConnectionReader {
    pub(crate) fn tcp_stream(&self) -> &TcpStream {
        #[allow(unreachable_patterns)] // TLS is only available in some client builds.
        match self {
            Self::Tcp { reader, .. } => reader.get_ref(),
            _ => unreachable!("server connections use plain TCP"),
        }
    }

    pub(crate) fn buffer(&self) -> &[u8] {
        delegate_reader!(self, buffer)
    }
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
