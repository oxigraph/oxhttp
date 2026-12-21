use crate::utils::invalid_data_error;
use std::io::{ErrorKind, Read, Result, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

type RustlsStream = rustls::StreamOwned<rustls::ClientConnection, TcpStream>;

pub(super) struct RustlsReader {
    stream: RustlsStream,
    pub(super) read_without_flushing: bool,
}

impl RustlsReader {
    pub(super) fn new(stream: RustlsStream) -> Self {
        Self {
            stream,
            read_without_flushing: false,
        }
    }

    #[inline]
    pub(super) fn get_ref(&self) -> &TcpStream {
        self.stream.get_ref()
    }

    pub(super) fn shutdown(&mut self, timeout: Duration) -> Result<()> {
        let rustls::StreamOwned { conn, sock } = &mut self.stream;
        if conn.is_handshaking() {
            return Ok(());
        }
        let deadline = Instant::now() + timeout;
        conn.send_close_notify();
        while conn.wants_write() {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(ErrorKind::TimedOut.into());
            }
            sock.set_write_timeout(Some(remaining))?;
            match conn.write_tls(sock) {
                Ok(0) => return Err(ErrorKind::WriteZero.into()),
                Ok(_) => {}
                Err(error) if error.kind() == ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }
}

impl Read for RustlsReader {
    #[inline]
    fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        if !self.read_without_flushing {
            return self.stream.read(buf);
        }
        // StreamOwned normally flushes pending TLS output before reading. An
        // upload can have pending output precisely because the peer stopped reading.
        loop {
            match self.stream.conn.reader().read(buf) {
                Err(error) if error.kind() == ErrorKind::WouldBlock => {}
                result => return result,
            }
            self.stream.conn.read_tls(&mut self.stream.sock)?;
            self.stream
                .conn
                .process_new_packets()
                .map_err(invalid_data_error)?;
        }
    }
}

impl Write for RustlsReader {
    #[inline]
    fn write(&mut self, buf: &[u8]) -> Result<usize> {
        self.stream.write(buf)
    }

    #[inline]
    fn flush(&mut self) -> Result<()> {
        self.stream.flush()
    }
}
