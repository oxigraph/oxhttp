//! Blocking HTTP server.

pub(crate) mod body;
mod decoder;
pub(crate) mod encoder;

use self::decoder::{decode_request_body, decode_request_headers};
use self::encoder::encode_response;
use crate::io::decoder::{comma_separated_header_values, has_connection_token};
use crate::io::BUFFER_CAPACITY;
use crate::model::header::{InvalidHeaderValue, CONTENT_TYPE, DATE, EXPECT, SERVER};
use crate::model::{
    BodySource, HeaderValue, Method, ReceivedRequestBody, Request, Response, StatusCode, Version,
};
use std::fmt;
use std::io::{BufReader, BufWriter, Cursor, Error, ErrorKind, Result, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::thread::{Builder as ThreadBuilder, JoinHandle};
use std::time::{Duration, SystemTime};

/// An HTTP server.
///
/// It uses a very simple threading mechanism: a new thread is started on each connection and closed when the client connection is closed.
/// To avoid crashes it is possible to set an upper bound to the number of concurrent connections using the [`Server::with_max_concurrent_connections`] function.
///
/// ```no_run
/// use std::net::{Ipv4Addr, Ipv6Addr};
/// use oxhttp::Server;
/// use oxhttp::model::{Response, StatusCode};
/// use std::time::Duration;
///
/// // Builds a new server that returns a 404 everywhere except for "/" where it returns the body 'home'
/// let mut server = Server::new(|request| {
///     if request.uri().path() == "/" {
///         Response::builder().body(b"home".as_slice()).unwrap()
///     } else {
///         Response::builder().status(StatusCode::NOT_FOUND).body(b"".as_slice()).unwrap()
///     }
/// });
/// // We bind the server to localhost on both IPv4 and v6
/// server = server.bind((Ipv4Addr::LOCALHOST, 8080)).bind((Ipv6Addr::LOCALHOST, 8080));
/// // Raise a timeout error if the client does not respond after 10s.
/// server = server.with_global_timeout(Duration::from_secs(10));
/// // Limits the number of concurrent connections to 128.
/// server = server.with_max_concurrent_connections(128);
/// // We spawn the server and block on it
/// server.spawn()?.join()?;
/// # Result::<_,Box<dyn std::error::Error>>::Ok(())
/// ```
#[allow(missing_copy_implementations)]
pub struct Server {
    serve_connection: Arc<ConnectionHandler>,
    socket_addrs: Vec<SocketAddr>,
    timeout: Option<Duration>,
    server: Option<HeaderValue>,
    max_concurrent_connections: Option<usize>,
}

type ConnectionHandler =
    dyn Fn(TcpStream, Option<Duration>, Option<&HeaderValue>) -> Result<()> + Send + Sync;

impl Server {
    /// Builds a server that calls `on_request` for each request.
    ///
    /// The request extensions contain a [`ConnectionWatch`].
    /// The server reads each response body on the same thread that calls the handler.
    /// The handler must return a final status code in the range 200 through 599.
    #[inline]
    pub fn new<B: BodySource>(
        on_request: impl Fn(Request<ReceivedRequestBody>) -> Response<B> + Send + Sync + 'static,
    ) -> Self {
        Self {
            serve_connection: Arc::new(move |stream, timeout, server| {
                accept_request(stream, &on_request, timeout, server)
            }),
            socket_addrs: Vec::new(),
            timeout: None,
            server: None,
            max_concurrent_connections: None,
        }
    }

    /// Ask the server to listen to a given socket when spawned.
    pub fn bind(mut self, addr: impl Into<SocketAddr>) -> Self {
        let addr = addr.into();
        if !self.socket_addrs.contains(&addr) {
            self.socket_addrs.push(addr);
        }
        self
    }

    /// Sets the default value for the [`Server`](https://httpwg.org/http-core/draft-ietf-httpbis-semantics-latest.html#field.server) header.
    #[inline]
    pub fn with_server_name(
        mut self,
        server: impl Into<String>,
    ) -> std::result::Result<Self, InvalidHeaderValue> {
        self.server = Some(HeaderValue::try_from(server.into())?);
        Ok(self)
    }

    /// Sets the global timeout value (applies to both read and write).
    #[inline]
    pub fn with_global_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    /// Sets a connection limit shared by all listening addresses. By default, there is no limit.
    ///
    /// Each connection occupies a slot until its serving thread finishes, including while it
    /// waits for another keep-alive request.
    #[inline]
    pub fn with_max_concurrent_connections(mut self, limit: usize) -> Self {
        self.max_concurrent_connections = Some(limit);
        self
    }

    /// Spawns the server by listening to the given addresses.
    ///
    /// Note that this method is not blocking.
    /// To wait for the server to terminate indefinitely, call [`join`](ListeningServer::join) on the result.
    pub fn spawn(self) -> Result<ListeningServer> {
        if self.max_concurrent_connections == Some(0) {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "the maximum number of concurrent connections must be greater than zero",
            ));
        }

        let listeners = self
            .socket_addrs
            .into_iter()
            .map(|addr| Ok((addr, TcpListener::bind(addr)?)))
            .collect::<Result<Vec<_>>>()?;
        let timeout = self.timeout;
        let connection_limit = self
            .max_concurrent_connections
            .map(|limit| Arc::new(ConnectionLimit::new(limit)));
        let listener_threads = listeners
                .into_iter()
                .map(|(listener_addr, listener)| {
                    let thread_name = format!("{listener_addr}: listener thread of OxHTTP");
                    let connection_limit = connection_limit.clone();
                    let serve_connection = Arc::clone(&self.serve_connection);
                    let server = self.server.clone();
                    ThreadBuilder::new().name(thread_name).spawn(move || {
                        for stream in listener.incoming() {
                            match stream {
                                Ok(stream) => {
                                    let peer_addr = match stream.peer_addr() {
                                        Ok(peer) => peer,
                                        Err(error) => {
                                            eprintln!("OxHTTP TCP error when attempting to get the peer address: {error}");
                                            continue;
                                        }
                                    };
                                    if let Err(error) = stream.set_nodelay(true) {
                                        eprintln!("OxHTTP TCP error when attempting to set the TCP_NODELAY option: {error}");
                                    }
                                    let thread_name = format!("{peer_addr}: responding thread of OxHTTP");
                                    let permit = connection_limit.as_ref().map(ConnectionLimit::acquire);
                                    let serve_connection = Arc::clone(&serve_connection);
                                    let server = server.clone();
                                    if let Err(error) = ThreadBuilder::new().name(thread_name).spawn(
                                        move || {
                                            let _permit = permit;
                                            if let Err(error) =
                                                serve_connection(stream, timeout, server.as_ref())
                                            {
                                                eprintln!(
                                                    "OxHTTP TCP error when writing response to {peer_addr}: {error}"
                                                )
                                            }
                                        }
                                    ) {
                                        eprintln!("OxHTTP thread spawn error: {error}");
                                    }
                                }
                                Err(error) => {
                                    eprintln!("OxHTTP TCP error when opening stream: {error}");
                                }
                            }
                        }
                    })
                })
                .collect::<Result<Vec<_>>>()?;
        Ok(ListeningServer {
            threads: listener_threads,
        })
    }
}

/// Handle to a running server created by [`Server::spawn`].
pub struct ListeningServer {
    threads: Vec<JoinHandle<()>>,
}

impl ListeningServer {
    /// Join the server threads and wait for them indefinitely except in case of crash.
    pub fn join(self) -> Result<()> {
        for thread in self.threads {
            thread.join().map_err(|e| {
                Error::other(if let Ok(e) = e.downcast::<&dyn fmt::Display>() {
                    format!("The server thread panicked with error: {e}")
                } else {
                    "The server thread panicked with an unknown error".into()
                })
            })?;
        }
        Ok(())
    }
}

fn accept_request<B: BodySource>(
    stream: TcpStream,
    on_request: &impl Fn(Request<ReceivedRequestBody>) -> Response<B>,
    timeout: Option<Duration>,
    server: Option<&HeaderValue>,
) -> Result<()> {
    stream.set_read_timeout(timeout)?;
    stream.set_write_timeout(timeout)?;
    let writer = Arc::new(stream.try_clone()?);
    let mut reader = BufReader::with_capacity(BUFFER_CAPACITY, stream);
    loop {
        let request = match decode_request_headers(&mut reader) {
            Ok(request) => request,
            Err(error) => {
                return if error.kind() == ErrorKind::ConnectionAborted {
                    Ok(())
                } else {
                    write_response(
                        &writer,
                        build_error(error),
                        server,
                        Version::HTTP_11,
                        false,
                        true,
                    )
                }
            }
        };
        let skip_body = request.method() == Method::HEAD;
        let request_version = request.version();
        let mut expect_continue = false;
        for expectation in comma_separated_header_values(request.headers(), &EXPECT) {
            if !expectation.eq_ignore_ascii_case(b"100-continue") {
                return write_response(
                    &writer,
                    build_text_response(
                        StatusCode::EXPECTATION_FAILED,
                        format!(
                            "Expect header value '{}' is not supported.",
                            String::from_utf8_lossy(expectation)
                        ),
                    ),
                    server,
                    request_version,
                    skip_body,
                    true,
                );
            }
            expect_continue = true;
        }

        let mut request = match decode_request_body(request, reader, Arc::clone(&writer)) {
            Ok(request) => request,
            Err(error) => {
                return write_response(
                    &writer,
                    build_error(error),
                    server,
                    request_version,
                    skip_body,
                    true,
                );
            }
        };
        let pending_continue = if expect_continue && request_version == Version::HTTP_11 {
            request.body_mut().expect_continue()
        } else {
            None
        };
        let close =
            request_version == Version::HTTP_10 || has_connection_token(request.headers(), "close");
        let returned_reader = (!close).then(|| request.body_mut().return_reader_on_drop());
        request
            .extensions_mut()
            .insert(ConnectionWatch(Arc::downgrade(&writer)));
        let response = on_request(request);
        let status = response.status().as_u16();
        let response = (200..600).contains(&status).then_some(response);
        if let Some(pending) = pending_continue {
            pending.before_response(&writer)?;
        }
        let Some(response) = response else {
            let mut response = Response::new(std::io::empty());
            *response.status_mut() = StatusCode::INTERNAL_SERVER_ERROR;
            write_response(&writer, response, server, request_version, skip_body, true)?;
            return writer.shutdown(Shutdown::Write);
        };
        let next_reader = returned_reader
            .filter(|_| {
                response.version() != Version::HTTP_10
                    && !has_connection_token(response.headers(), "close")
            })
            .and_then(|reader| reader.try_recv().ok()?.into_drained_reader());
        write_response(
            &writer,
            response,
            server,
            request_version,
            skip_body,
            next_reader.is_none(),
        )?;
        let Some(next_reader) = next_reader else {
            // A retained request body may still hold the reading socket handle.
            return writer.shutdown(Shutdown::Write);
        };
        reader = next_reader;
    }
}

fn write_response(
    stream: &TcpStream,
    mut response: Response<impl BodySource>,
    server: Option<&HeaderValue>,
    request_version: Version,
    skip_body: bool,
    close: bool,
) -> Result<()> {
    let headers = response.headers_mut();
    headers.entry(DATE).or_insert_with(|| {
        HeaderValue::try_from(httpdate::fmt_http_date(SystemTime::now()))
            .expect("an HTTP date is a valid header value")
    });
    if let Some(server) = server {
        headers.entry(SERVER).or_insert_with(|| server.clone());
    }
    encode_response(
        &mut response,
        BufWriter::with_capacity(BUFFER_CAPACITY, stream),
        request_version,
        skip_body,
        close,
    )?
    .flush()
}

fn build_error(error: Error) -> Response<Cursor<Vec<u8>>> {
    build_text_response(
        match error.kind() {
            ErrorKind::TimedOut | ErrorKind::WouldBlock => StatusCode::REQUEST_TIMEOUT,
            ErrorKind::InvalidData => StatusCode::BAD_REQUEST,
            ErrorKind::Unsupported => StatusCode::NOT_IMPLEMENTED,
            _ => StatusCode::INTERNAL_SERVER_ERROR,
        },
        error.to_string(),
    )
}

fn build_text_response(status: StatusCode, text: String) -> Response<Cursor<Vec<u8>>> {
    Response::builder()
        .status(status)
        .header(CONTENT_TYPE, "text/plain; charset=utf-8")
        .body(Cursor::new(text.into_bytes()))
        .unwrap()
}

/// A nonblocking check for whether the peer has disconnected.
///
/// Get it from the server request with `request.extensions().get::<ConnectionWatch>()`.
/// Cloning or retaining it does not keep the connection open.
#[derive(Clone, Debug)]
pub struct ConnectionWatch(Weak<TcpStream>);

impl ConnectionWatch {
    /// Returns true if the operating system reports that the socket is disconnected
    /// or the socket has been dropped.
    ///
    /// A client that closes only its sending side can still receive a response.
    /// A false result means the check found no confirmed disconnect. Detection
    /// depends on the operating system and can miss even a fully closed client.
    pub fn is_disconnected(&self) -> bool {
        let Some(stream) = self.0.upgrade() else {
            return true;
        };
        stream.peer_addr().is_err_and(|error| {
            matches!(
                error.kind(),
                ErrorKind::NotConnected | ErrorKind::ConnectionReset | ErrorKind::ConnectionAborted
            )
        })
    }
}

struct ConnectionLimit {
    available: Mutex<usize>,
    slot_available: Condvar,
}

impl ConnectionLimit {
    fn new(max: usize) -> Self {
        Self {
            available: Mutex::new(max),
            slot_available: Condvar::new(),
        }
    }

    fn acquire(self: &Arc<Self>) -> ConnectionPermit {
        let mut available = self
            .slot_available
            .wait_while(self.available.lock().unwrap(), |available| *available == 0)
            .unwrap();
        *available -= 1;
        ConnectionPermit(Arc::clone(self))
    }
}

struct ConnectionPermit(Arc<ConnectionLimit>);

impl Drop for ConnectionPermit {
    fn drop(&mut self) {
        *self.0.available.lock().unwrap() += 1;
        self.0.slot_available.notify_one();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::header::CONNECTION;
    use std::cell::Cell;
    use std::io::Read;
    use std::net::{Ipv4Addr, Ipv6Addr};
    use std::thread::sleep;

    #[test]
    fn test_failed_bind_releases_earlier_listener() -> Result<()> {
        let first = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let occupied = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let first_addr = first.local_addr()?;
        drop(first);

        let result = Server::new(|_| Response::new(std::io::empty()))
            .bind(first_addr)
            .bind(occupied.local_addr()?)
            .spawn();
        assert_eq!(result.err().unwrap().kind(), ErrorKind::AddrInUse);
        let _rebound = TcpListener::bind(first_addr)?;
        Ok(())
    }

    #[test]
    fn test_regular_http_operations() -> Result<()> {
        test_server("localhost", 9999, [
            "GET / HTTP/1.1\nhost: localhost:9999\n\n",
            "POST /foo HTTP/1.1\nhost: localhost:9999\nconnection:close\ncontent-length:4\n\nabcd",
        ], [
            "HTTP/1.1 200 OK\r\nserver: OxHTTP/1.0\r\ncontent-length: 4\r\n\r\nhome",
            "HTTP/1.1 404 Not Found\r\nconnection: close\r\nserver: OxHTTP/1.0\r\ncontent-length: 0\r\n\r\n"
        ])
    }

    #[test]
    fn test_continue_expectations() -> Result<()> {
        for (version, expect, body, wait_for_continue) in [
            ("HTTP/1.0", "100-continue", "abcd", false),
            ("HTTP/1.1", "100-continue", "", false),
            (
                "HTTP/1.1",
                ", 100-Continue,\t100-continue,\r\nExpect: 100-continue",
                "abcd",
                true,
            ),
        ] {
            let len = body.len();
            let request = format!(
                "POST / {version}\r\nHost: localhost\r\nExpect: {expect}\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n"
            );
            let response = test_exchange(
                request.as_bytes(),
                |request| Response::new(Cursor::new(request.into_body().to_vec().unwrap())),
                |client| {
                    if wait_for_continue {
                        read_continue(client)?;
                    }
                    client.write_all(body.as_bytes())
                },
            )?;
            assert_eq!(
                without_date_headers(&response),
                format!(
                    "HTTP/1.1 200 OK\r\nconnection: close\r\ncontent-length: {len}\r\n\r\n{body}"
                ),
                "{version} request with Expect: {expect} and {len} body bytes"
            );
        }
        Ok(())
    }

    #[test]
    fn test_continue_before_streaming_response_that_reads_the_upload() -> Result<()> {
        use crate::model::BodyFraming;

        static PREFIX: [u8; 2 * BUFFER_CAPACITY] = [b'a'; 2 * BUFFER_CAPACITY];

        struct Echo(std::io::Chain<&'static [u8], ReceivedRequestBody>);

        impl Read for Echo {
            fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
                self.0.read(buf)
            }
        }

        impl BodySource for Echo {
            fn framing(&self) -> BodyFraming<'_> {
                let (prefix, body) = self.0.get_ref();
                BodyFraming::Fixed(prefix.len() as u64 + body.len().unwrap())
            }
        }

        let response = test_exchange(
            b"POST / HTTP/1.1\r\nHost: localhost\r\nExpect: 100-continue\r\nContent-Length: 4\r\n\r\n",
            |request| Response::new(Echo(PREFIX.as_slice().chain(request.into_body()))),
            |client| {
                read_continue(client)?;
                client.write_all(b"abcd")
            },
        )?;
        let head = format!(
            "HTTP/1.1 200 OK\r\nconnection: close\r\ncontent-length: {}\r\n\r\n",
            PREFIX.len() + 4
        );
        assert_eq!(
            without_date_headers(&response)
                .strip_prefix(&head)
                .unwrap()
                .as_bytes(),
            [&PREFIX[..], b"abcd"].concat()
        );
        Ok(())
    }

    fn read_continue(client: &mut TcpStream) -> Result<()> {
        const CONTINUE: &[u8] = b"HTTP/1.1 100 Continue\r\n\r\n";
        let mut interim = [0; CONTINUE.len()];
        client.read_exact(&mut interim)?;
        assert_eq!(interim, CONTINUE);
        Ok(())
    }

    #[test]
    fn test_reuse_after_draining_buffered_request_bodies() -> Result<()> {
        let requests = b"\
GET / HTTP/1.1\r\nHost: localhost\r\n\r\n\
POST /fixed HTTP/1.1\r\nHost: localhost\r\nContent-Length: 4\r\n\r\nabcd\
POST /chunked HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: , chunked,\r\nTransfer-Encoding: ,\r\n\r\n\
2\r\nab\r\n2\r\ncd\r\n0\r\nX-Trailer: yes\r\n\r\n\
GET /last HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n";
        let responses = serve_test_requests(requests, |request| {
            let (parts, mut body) = request.into_parts();
            if parts.uri.path() == "/fixed" {
                let mut byte = [0];
                body.read_exact(&mut byte).unwrap();
                assert_eq!(byte, *b"a");
            }
            drop(body);
            Response::new(Cursor::new(parts.uri.path().as_bytes().to_vec()))
        })?;
        assert_eq!(
            responses,
            concat!(
                "HTTP/1.1 200 OK\r\ncontent-length: 1\r\n\r\n/",
                "HTTP/1.1 200 OK\r\ncontent-length: 6\r\n\r\n/fixed",
                "HTTP/1.1 200 OK\r\ncontent-length: 8\r\n\r\n/chunked",
                "HTTP/1.1 200 OK\r\nconnection: close\r\ncontent-length: 5\r\n\r\n/last",
            )
        );
        Ok(())
    }

    #[test]
    fn test_incomplete_upload_gets_handler_response() -> Result<()> {
        for body in [
            "Content-Length: 4\r\n\r\nab",
            "Transfer-Encoding: chunked\r\n\r\n4\r\nab",
            "Transfer-Encoding: chunked\r\n\r\n2\r\nab\r\n0\r\nX-Trailer: yes\r\n",
            "Content-Encoding: gzip\r\nContent-Length: 100\r\n\r\n",
            "Expect: 100-continue\r\nContent-Length: 4\r\n\r\n",
            "Connection: close\r\nContent-Length: 4\r\n\r\nab",
        ] {
            let request = format!("POST / HTTP/1.1\r\nHost: localhost\r\n{body}");
            let responses = serve_test_requests(request.as_bytes(), |mut request| {
                assert_eq!(request.body_mut().read(&mut []).unwrap(), 0);
                Response::builder()
                    .status(StatusCode::PAYLOAD_TOO_LARGE)
                    .body(b"stop".as_slice())
                    .unwrap()
            })?;
            assert_eq!(
                responses,
                "HTTP/1.1 413 Payload Too Large\r\nconnection: close\r\ncontent-length: 4\r\n\r\nstop"
            );
        }
        Ok(())
    }

    #[test]
    fn test_connection_watch_allows_client_write_half_close() -> Result<()> {
        let response = test_exchange(
            b"POST / HTTP/1.1\r\nHost: localhost\r\nContent-Length: 1\r\n\r\n",
            |mut request| {
                assert_eq!(
                    request.body_mut().read(&mut [0]).unwrap_err().kind(),
                    ErrorKind::ConnectionAborted
                );
                let watch = request.extensions().get::<ConnectionWatch>().unwrap();
                assert!(!watch.is_disconnected());
                Response::new(b"ok".as_slice())
            },
            |client| client.shutdown(Shutdown::Write),
        )?;
        assert!(response.ends_with("\r\n\r\nok"));
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_connection_watch_detects_reset() -> Result<()> {
        let (client, stream) = tcp_pair()?;
        stream.set_read_timeout(client.read_timeout()?)?;
        let stream = Arc::new(stream);
        let watch = ConnectionWatch(Arc::downgrade(&stream));

        // On Linux, closing a socket with unread data sends a reset.
        stream.as_ref().write_all(b"x")?;
        assert_eq!(client.peek(&mut [0])?, 1);
        drop(client);
        assert_eq!(
            stream.as_ref().read(&mut [0]).unwrap_err().kind(),
            ErrorKind::ConnectionReset
        );
        assert!(watch.is_disconnected());
        Ok(())
    }

    #[test]
    fn test_retained_request_body_closes_connection() -> Result<()> {
        let (mut client, stream) = tcp_pair()?;
        client.write_all(b"POST / HTTP/1.1\r\nHost: localhost\r\nContent-Length: 4\r\n\r\nabcd")?;
        let retained = Cell::new(None);
        accept_request(
            stream,
            &|mut request| {
                let watch = request
                    .extensions_mut()
                    .remove::<ConnectionWatch>()
                    .unwrap();
                retained.set(Some((request.into_body(), watch)));
                Response::new(b"ok".as_slice())
            },
            Some(Duration::from_secs(2)),
            None,
        )?;
        let (body, watch) = retained.into_inner().unwrap();
        assert!(!watch.is_disconnected());
        let mut responses = String::new();
        client.read_to_string(&mut responses)?;
        assert_eq!(
            without_date_headers(&responses),
            "HTTP/1.1 200 OK\r\nconnection: close\r\ncontent-length: 2\r\n\r\nok"
        );
        assert_eq!(body.to_string()?, "abcd");
        assert!(watch.is_disconnected());
        Ok(())
    }

    #[cfg(feature = "flate2")]
    #[test]
    fn test_read_compressed_request_after_continue() -> Result<()> {
        use flate2::write::{GzEncoder, ZlibEncoder};
        use flate2::Compression;

        let mut gzip_members = Vec::new();
        for word in [b"hello", b"world"] {
            let mut gzip = GzEncoder::new(&mut gzip_members, Compression::default());
            gzip.write_all(word)?;
            gzip.finish()?;
        }
        let mut zlib = ZlibEncoder::new(Vec::new(), Compression::default());
        zlib.write_all(&gzip_members)?;
        let compressed = zlib.finish()?;

        let response = test_exchange(
            b"POST / HTTP/1.1\r\nHost: localhost\r\nExpect: 100-continue\r\nContent-Encoding: GZIP, Deflate\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
            |mut request| {
                let mut decoded = Vec::new();
                request.body_mut().read_to_end(&mut decoded).unwrap();
                assert_eq!(request.body().trailers().unwrap()["x-test"], "yes");
                Response::new(Cursor::new(decoded))
            },
            |client| {
                read_continue(client)?;
                write!(client, "{:X}\r\n", compressed.len())?;
                client.write_all(&compressed)?;
                client.write_all(b"\r\n0\r\nX-Test: yes\r\n\r\n")
            },
        )?;
        assert!(response.ends_with("\r\n\r\nhelloworld"));
        Ok(())
    }

    #[cfg(feature = "flate2")]
    #[test]
    fn test_read_compressed_request_with_incomplete_framing() -> Result<()> {
        use flate2::write::ZlibEncoder;
        use flate2::Compression;

        let mut zlib = ZlibEncoder::new(Vec::new(), Compression::default());
        zlib.write_all(b"hello")?;
        let compressed = zlib.finish()?;
        let response = test_exchange(
            b"POST / HTTP/1.1\r\nHost: localhost\r\nContent-Encoding: deflate\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
            |request| {
                assert!(request.into_body().to_vec().is_err());
                Response::builder()
                    .status(StatusCode::BAD_REQUEST)
                    .body(b"incomplete".as_slice())
                    .unwrap()
            },
            |client| {
                write!(client, "{:X}\r\n", compressed.len())?;
                client.write_all(&compressed)?;
                client.write_all(b"\r\n")?;
                client.shutdown(Shutdown::Write)
            },
        )?;
        assert!(response.starts_with("HTTP/1.1 400 Bad Request\r\n"));
        assert!(response.ends_with("\r\n\r\nincomplete"));
        Ok(())
    }

    #[cfg(feature = "flate2")]
    #[test]
    fn test_reuse_after_draining_buffered_compressed_request_body() -> Result<()> {
        use flate2::write::GzEncoder;
        use flate2::Compression;

        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(b"hello")?;
        let compressed = encoder.finish()?;

        let mut requests = Vec::new();
        write!(
            requests,
            "POST / HTTP/1.1\r\nHost: localhost\r\nContent-Encoding: gzip\r\nTransfer-Encoding: chunked\r\n\r\n{:X}\r\n",
            compressed.len()
        )?;
        requests.extend_from_slice(&compressed);
        requests.extend_from_slice(
            b"\r\n0\r\nX-Trailer: yes\r\n\r\nGET /last HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        );
        let responses = serve_test_requests(&requests, |mut request| {
            if request.uri().path() == "/" {
                let mut byte = [0];
                request.body_mut().read_exact(&mut byte).unwrap();
                assert_eq!(byte, *b"h");
            }
            Response::new(b"ok".as_slice())
        })?;
        assert_eq!(
            responses,
            concat!(
                "HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok",
                "HTTP/1.1 200 OK\r\nconnection: close\r\ncontent-length: 2\r\n\r\nok",
            )
        );
        Ok(())
    }

    fn serve_test_requests<B: BodySource>(
        requests: &[u8],
        on_request: impl Fn(Request<ReceivedRequestBody>) -> Response<B> + Send + Sync + 'static,
    ) -> Result<String> {
        let response = test_exchange(requests, on_request, |_| Ok(()))?;
        Ok(without_date_headers(&response))
    }

    fn test_exchange<B: BodySource>(
        requests: &[u8],
        on_request: impl Fn(Request<ReceivedRequestBody>) -> Response<B> + Send + Sync + 'static,
        exchange: impl FnOnce(&mut TcpStream) -> Result<()>,
    ) -> Result<String> {
        let (mut client, stream) = tcp_pair()?;
        client.write_all(requests)?;
        let server = ThreadBuilder::new().spawn(move || {
            accept_request(stream, &on_request, Some(Duration::from_secs(5)), None)
        })?;
        exchange(&mut client)?;
        let mut responses = String::new();
        client.read_to_string(&mut responses)?;
        server.join().unwrap()?;
        Ok(responses)
    }

    fn tcp_pair() -> Result<(TcpStream, TcpStream)> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let client = TcpStream::connect(listener.local_addr()?)?;
        client.set_read_timeout(Some(Duration::from_secs(2)))?;
        Ok((client, listener.accept()?.0))
    }

    fn without_date_headers(response: &str) -> String {
        response
            .split_inclusive("\r\n")
            .filter(|line| !line.starts_with("date: "))
            .collect()
    }

    #[test]
    fn test_server_generates_date_for_server_errors() -> Result<()> {
        let before = SystemTime::now() - Duration::from_secs(1);
        let response = test_exchange(
            b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
            |_| {
                let mut response = Response::new(std::io::empty());
                *response.status_mut() = StatusCode::INTERNAL_SERVER_ERROR;
                response
            },
            |_| Ok(()),
        )?;
        assert!(response.starts_with("HTTP/1.1 500 Internal Server Error\r\n"));
        let (headers, _) = response.split_once("\r\n\r\n").unwrap();
        let mut dates = headers
            .lines()
            .filter_map(|line| line.strip_prefix("date: "));
        let value = dates.next().unwrap();
        assert_eq!(dates.next(), None);
        let time = httpdate::parse_http_date(value).unwrap();
        assert_eq!(httpdate::fmt_http_date(time), value);
        assert!((before..=SystemTime::now()).contains(&time));
        Ok(())
    }

    #[test]
    fn test_bad_request() -> Result<()> {
        test_server(
            "::1", 9998,
            ["GET / HTTP/1.1\nhost: localhost:9999\nfoo\n\n"],
            ["HTTP/1.1 400 Bad Request\r\nconnection: close\r\ncontent-type: text/plain; charset=utf-8\r\nserver: OxHTTP/1.0\r\ncontent-length: 19\r\n\r\ninvalid header name"],
        )
    }

    #[test]
    fn test_request_header_read_timeout() -> Result<()> {
        let (mut client, stream) = tcp_pair()?;
        client.write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n")?;
        accept_request(
            stream,
            &|_| -> Response<std::io::Empty> { panic!("Incomplete request reached the handler") },
            Some(Duration::from_millis(50)),
            None,
        )?;
        let mut response = String::new();
        client.read_to_string(&mut response)?;
        assert!(response.starts_with("HTTP/1.1 408 Request Timeout\r\nconnection: close\r\n"));
        Ok(())
    }

    #[test]
    fn test_invalid_handler_status_gets_a_final_response() -> Result<()> {
        for status in [103, 600] {
            let response =
                serve_test_requests(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n", move |_| {
                    Response::builder()
                        .status(status)
                        .body(b"handler body".as_slice())
                        .unwrap()
                })?;
            assert_eq!(
                response,
                "HTTP/1.1 500 Internal Server Error\r\nconnection: close\r\ncontent-length: 0\r\n\r\n"
            );
        }
        Ok(())
    }

    #[test]
    fn test_head_response_ends_at_headers_on_a_persistent_connection() -> Result<()> {
        let response = serve_test_requests(
            concat!(
                "HEAD / HTTP/1.1\r\nHost: localhost\r\n\r\n",
                "GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"
            )
            .as_bytes(),
            |_| Response::new(b"hello".as_slice()),
        )?;
        assert_eq!(
            response,
            concat!(
                "HTTP/1.1 200 OK\r\n\r\n",
                "HTTP/1.1 200 OK\r\nconnection: close\r\ncontent-length: 5\r\n\r\nhello"
            )
        );
        Ok(())
    }

    #[test]
    fn test_head_errors_after_header_decoding_have_no_body() -> Result<()> {
        for (headers, status) in [
            (
                "Host: localhost\r\nContent-Length: nope\r\n",
                "400 Bad Request",
            ),
            (
                "Host: localhost\r\nExpect: unknown\r\n",
                "417 Expectation Failed",
            ),
        ] {
            let request = format!("HEAD / HTTP/1.1\r\n{headers}\r\n");
            let response = serve_test_requests(request.as_bytes(), |_| -> Response<&[u8]> {
                panic!("Invalid request reached the handler")
            })?;
            assert_eq!(
                response,
                format!(
                    "HTTP/1.1 {status}\r\nconnection: close\r\ncontent-type: text/plain; charset=utf-8\r\n\r\n"
                )
            );
        }
        Ok(())
    }

    #[test]
    fn test_connection_close_preserves_response_headers_and_framing() -> Result<()> {
        use crate::model::header::{CONTENT_LENGTH, TRANSFER_ENCODING};

        for (request_connection, response_connection) in [
            (
                "Connection: keep-alive\r\nConnection: keep-alive, \tClOsE\r\n",
                "keep-alive",
            ),
            ("", "keep-alive, \tClOsE \t"),
        ] {
            let requests = format!(
                "GET /first HTTP/1.1\r\nHost: localhost\r\n{request_connection}\r\n\
                 GET /next HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"
            );
            let response = test_exchange(
                requests.as_bytes(),
                move |request| {
                    assert_eq!(request.uri().path(), "/first");
                    Response::builder()
                        .header("accept-encoding", "gzip")
                        .header("date", "Sun, 06 Nov 1994 08:49:37 GMT")
                        .header(CONNECTION, response_connection)
                        .header(CONTENT_LENGTH, "0")
                        .header(TRANSFER_ENCODING, "chunked")
                        .body(b"test".as_slice())
                        .unwrap()
                },
                |_| Ok(()),
            )?;
            assert_eq!(
                response,
                concat!(
                    "HTTP/1.1 200 OK\r\nconnection: close\r\naccept-encoding: gzip\r\n",
                    "date: Sun, 06 Nov 1994 08:49:37 GMT\r\ncontent-length: 4\r\n\r\ntest"
                )
            );
        }
        Ok(())
    }

    #[test]
    fn test_request_transfer_coding_errors() -> Result<()> {
        for (version, fields, status) in [
            (
                "HTTP/1.1",
                "custom; option=\"a,b\"\r\nTransfer-Encoding: ChUnKeD",
                StatusCode::NOT_IMPLEMENTED,
            ),
            ("HTTP/1.1", "gzip", StatusCode::BAD_REQUEST),
            (
                "HTTP/1.1",
                "chunked, gzip, chunked",
                StatusCode::BAD_REQUEST,
            ),
            (
                "HTTP/1.1",
                "custom; option, chunked",
                StatusCode::BAD_REQUEST,
            ),
            (
                "HTTP/1.1",
                "gzip, chunked\r\nContent-Length: 0",
                StatusCode::BAD_REQUEST,
            ),
            ("HTTP/1.0", "chunked", StatusCode::BAD_REQUEST),
        ] {
            let request = format!(
                "POST / {version}\r\nHost: localhost\r\nTransfer-Encoding: {fields}\r\n\r\n"
            );
            let response =
                serve_test_requests(request.as_bytes(), |_| -> Response<std::io::Empty> {
                    panic!("Invalid transfer encoding reached the handler")
                })?;
            assert!(response.starts_with(&format!("HTTP/1.1 {status}\r\nconnection: close\r\n")));
        }
        Ok(())
    }

    #[test]
    fn test_stream_response_with_http_10_on_either_side() -> Result<()> {
        use crate::model::BodyFraming;

        struct Stream(&'static [u8]);

        impl Read for Stream {
            fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
                self.0.read(buf)
            }
        }

        impl BodySource for Stream {
            fn framing(&self) -> BodyFraming<'_> {
                BodyFraming::Chunked { trailers: None }
            }
        }

        for (wire, uri, response_version, status_line) in [
            (
                "GET /search?q=term HTTP/1.0\r\n\r\n",
                "/search?q=term",
                Version::HTTP_11,
                "HTTP/1.1 200 OK",
            ),
            (
                "GET / HTTP/1.1\r\nHost: localhost\r\n\r\n",
                "http://localhost/",
                Version::HTTP_10,
                "HTTP/1.0 200 OK",
            ),
        ] {
            let response = serve_test_requests(wire.as_bytes(), move |request| {
                assert_eq!(request.uri(), uri);
                Response::builder()
                    .version(response_version)
                    .body(Stream(b"streamed"))
                    .unwrap()
            })?;
            assert_eq!(
                response,
                format!("{status_line}\r\nconnection: close\r\n\r\nstreamed")
            );
        }
        Ok(())
    }

    #[test]
    fn test_bad_expect() -> Result<()> {
        test_server(
            "127.0.0.1", 9997,
            ["GET / HTTP/1.1\nhost: localhost:9999\nexpect: 100-continue\nexpect: bad\n\n"],
            ["HTTP/1.1 417 Expectation Failed\r\nconnection: close\r\ncontent-type: text/plain; charset=utf-8\r\nserver: OxHTTP/1.0\r\ncontent-length: 43\r\n\r\nExpect header value 'bad' is not supported."],
        )
    }

    #[cfg(feature = "client")]
    #[test]
    fn test_owned_request_and_thread_local_response() -> Result<()> {
        use crate::Client;
        use std::rc::Rc;
        use std::thread;

        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let uri = format!("http://{}/", listener.local_addr()?);
        let timeout = Duration::from_secs(5);
        let server = Server::new(|request| {
            let data = request.into_body().to_vec().unwrap();
            let reader: Box<dyn BodySource> = Box::new(Cursor::new(Rc::<[u8]>::from(data)));
            Response::new(reader)
        });
        let server_thread = thread::spawn(move || {
            let (stream, _) = listener.accept()?;
            (server.serve_connection)(stream, Some(timeout), None)
        });

        let data = Rc::<[u8]>::from(b"streamed in both directions".as_slice());
        let request = Request::post(uri).body(Cursor::new(&data)).unwrap();
        let response = Client::new()
            .with_global_timeout(timeout)
            .request(request)?;
        let data_received = thread::spawn(move || response.into_body().to_string())
            .join()
            .unwrap()?;
        server_thread.join().unwrap()?;
        assert_eq!(data_received.as_bytes(), data.as_ref());
        Ok(())
    }

    fn test_server(
        request_host: &'static str,
        server_port: u16,
        requests: impl IntoIterator<Item = &'static str>,
        responses: impl IntoIterator<Item = &'static str>,
    ) -> Result<()> {
        Server::new(|request| {
            if request.uri().path() == "/" {
                Response::builder().body(b"home".as_slice()).unwrap()
            } else {
                Response::builder()
                    .status(StatusCode::NOT_FOUND)
                    .body(b"".as_slice())
                    .unwrap()
            }
        })
        .bind((Ipv4Addr::LOCALHOST, server_port))
        .bind((Ipv6Addr::LOCALHOST, server_port))
        .with_server_name("OxHTTP/1.0")
        .unwrap()
        .with_global_timeout(Duration::from_secs(1))
        .spawn()?;
        sleep(Duration::from_millis(100)); // Makes sure the server is up
        let mut stream = TcpStream::connect((request_host, server_port))?;
        for (request, response) in requests.into_iter().zip(responses) {
            stream.write_all(request.as_bytes())?;
            assert_response_with_date(&mut stream, response)?;
        }
        Ok(())
    }

    fn assert_response_with_date(stream: &mut TcpStream, expected: &str) -> Result<()> {
        const DATE_LINE_LEN: usize = b"date: Thu, 01 Jan 1970 00:00:00 GMT\r\n".len();
        let mut output = vec![0; expected.len() + DATE_LINE_LEN];
        stream.read_exact(&mut output)?;
        assert_eq!(
            without_date_headers(std::str::from_utf8(&output).unwrap()),
            expected
        );
        Ok(())
    }

    #[test]
    fn test_connection_limit_is_shared_across_listeners() -> Result<()> {
        const RESPONSE: &str = "HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n";
        let server_port = 9996;
        let request = b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n";
        let timeout = Duration::from_secs(5);
        Server::new(|_| Response::new(b"".as_slice()))
            .bind((Ipv4Addr::LOCALHOST, server_port))
            .bind((Ipv6Addr::LOCALHOST, server_port))
            .with_global_timeout(timeout)
            .with_max_concurrent_connections(1)
            .spawn()?;

        let mut first = TcpStream::connect((Ipv4Addr::LOCALHOST, server_port))?;
        first.set_read_timeout(Some(timeout))?;
        first.write_all(request)?;
        assert_response_with_date(&mut first, RESPONSE)?;

        let mut waiting = TcpStream::connect((Ipv6Addr::LOCALHOST, server_port))?;
        waiting.write_all(request)?;
        waiting.set_read_timeout(Some(Duration::from_millis(100)))?;
        let error = waiting.read(&mut [0]).unwrap_err();
        assert!(matches!(
            error.kind(),
            ErrorKind::TimedOut | ErrorKind::WouldBlock
        ));

        drop(first);
        waiting.set_read_timeout(Some(timeout))?;
        assert_response_with_date(&mut waiting, RESPONSE)?;
        Ok(())
    }
}
