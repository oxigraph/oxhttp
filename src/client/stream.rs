use crate::io::BUFFER_CAPACITY;
use std::io::{BufRead, BufReader, ErrorKind, Read, Result, Write};
use std::net::TcpStream;
use std::time::Duration;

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
use super::rustls_reader::RustlsReader as TlsStream;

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

impl ConnectionReader {
    pub(super) fn writer(&mut self) -> &mut dyn Write {
        delegate_reader!(self, get_mut)
    }

    pub(super) fn buffer(&self) -> &[u8] {
        delegate_reader!(self, buffer)
    }

    pub(super) fn set_read_without_flushing(&mut self, _enabled: bool) {
        #[cfg(all(
            not(feature = "native-tls"),
            any(
                feature = "rustls-aws-lc-webpki",
                feature = "rustls-ring-webpki",
                feature = "rustls-aws-lc-native",
                feature = "rustls-ring-native"
            )
        ))]
        if let Self::Tls(reader) = self {
            reader.get_mut().read_without_flushing = _enabled;
        }
    }

    pub(super) fn stop_upload(&self) {
        #[allow(irrefutable_let_patterns)] // TLS is feature-gated.
        if let Self::Tcp(reader) = self {
            let _ = reader.get_ref().shutdown(std::net::Shutdown::Write);
        }
    }

    pub(super) fn is_idle_tcp_usable(&self) -> bool {
        #[allow(unreachable_patterns)] // TLS is feature-gated.
        let socket = match self {
            Self::Tcp(reader) => reader.get_ref(),
            // TLS sockets can have readable protocol records while idle.
            _ => return true,
        };
        if socket.set_nonblocking(true).is_err() {
            return false;
        }
        let result = socket.peek(&mut [0]);
        socket.set_nonblocking(false).is_ok()
            && matches!(result, Err(error) if error.kind() == ErrorKind::WouldBlock)
    }

    pub(super) fn set_timeouts(&self, timeout: Option<Duration>) -> Result<()> {
        let socket = self.tcp_stream();
        socket.set_read_timeout(timeout)?;
        socket.set_write_timeout(timeout)
    }

    pub(super) fn tcp_stream(&self) -> &TcpStream {
        match self {
            Self::Tcp(reader) => reader.get_ref(),
            #[cfg(any(
                feature = "native-tls",
                feature = "rustls-aws-lc-webpki",
                feature = "rustls-ring-webpki",
                feature = "rustls-aws-lc-native",
                feature = "rustls-ring-native"
            ))]
            Self::Tls(reader) => reader.get_ref().get_ref(),
        }
    }
}

#[cfg(any(
    feature = "native-tls",
    feature = "rustls-aws-lc-webpki",
    feature = "rustls-ring-webpki",
    feature = "rustls-aws-lc-native",
    feature = "rustls-ring-native"
))]
impl Drop for ConnectionReader {
    fn drop(&mut self) {
        if let Self::Tls(reader) = self {
            let stream = reader.get_mut();
            // Pool eviction can drop connections while holding the pool lock.
            // Let's avoid blocking the client for that
            if stream.get_ref().set_nonblocking(true).is_ok() {
                let _ = stream.shutdown();
            }
        }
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
