//! Blocking HTTP client with optional TLS support.

#![allow(unreachable_code, clippy::needless_return)]

pub(crate) mod body;
mod decoder;
mod encoder;
mod hsts;
mod pool;
mod redirect;
mod referrer;
#[cfg(all(
    not(feature = "native-tls"),
    any(
        feature = "rustls-aws-lc-webpki",
        feature = "rustls-ring-webpki",
        feature = "rustls-aws-lc-native",
        feature = "rustls-ring-native"
    )
))]
mod rustls_reader;
mod stream;
mod upload;

use self::decoder::decode_response;
use self::hsts::Hsts;
use self::pool::{Lease, Origin, Pool};
use self::redirect::{is_redirect, RedirectBody};
use self::referrer::Referrer;
use self::stream::ConnectionReader;
use self::upload::send_request;
use crate::io::decoder::has_connection_token;
use crate::model::header::{
    InvalidHeaderValue, ACCEPT_CHARSET, ACCEPT_ENCODING, ACCESS_CONTROL_ALLOW_METHODS,
    ACCESS_CONTROL_REQUEST_HEADERS, AUTHORIZATION, CONNECTION, CONTENT_ENCODING, CONTENT_LANGUAGE,
    CONTENT_LENGTH, CONTENT_LOCATION, CONTENT_TYPE, COOKIE, DATE, EXPECT, HOST, LOCATION, ORIGIN,
    PROXY_AUTHORIZATION, RANGE, TE, TRANSFER_ENCODING, UPGRADE, USER_AGENT, VIA,
};
use crate::model::uri::Scheme;
use crate::model::{
    BodyFraming, BodySource, HeaderValue, Method, ReceivedResponseBody, Request, Response,
    StatusCode, Uri,
};
use crate::utils::{invalid_data_error, invalid_input_error, unsupported_error};
use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use http::Version;
#[cfg(feature = "native-tls")]
use native_tls::TlsConnector;
use percent_encoding::percent_decode_str;
#[cfg(all(
    any(feature = "rustls-aws-lc-webpki", feature = "rustls-ring-webpki"),
    not(feature = "native-tls"),
    not(feature = "rustls-aws-lc-native"),
    not(feature = "rustls-ring-native"),
))]
use rustls::RootCertStore;
#[cfg(all(
    any(
        feature = "rustls-aws-lc-webpki",
        feature = "rustls-ring-webpki",
        feature = "rustls-aws-lc-native",
        feature = "rustls-ring-native"
    ),
    not(feature = "native-tls")
))]
use rustls::{crypto::CryptoProvider, ClientConfig, ClientConnection, StreamOwned};
#[cfg(all(
    any(
        feature = "rustls-aws-lc-webpki",
        feature = "rustls-ring-webpki",
        feature = "rustls-aws-lc-native",
        feature = "rustls-ring-native"
    ),
    not(feature = "native-tls")
))]
use rustls_pki_types::ServerName;
#[cfg(all(
    any(feature = "rustls-aws-lc-native", feature = "rustls-ring-native"),
    not(feature = "native-tls")
))]
use rustls_platform_verifier::BuilderVerifierExt;
use std::borrow::Cow;
use std::io::{Error, ErrorKind, Result};
use std::mem::take;
use std::net::{Ipv6Addr, SocketAddr, TcpStream, ToSocketAddrs};
#[cfg(all(
    any(
        feature = "rustls-aws-lc-webpki",
        feature = "rustls-ring-webpki",
        feature = "rustls-aws-lc-native",
        feature = "rustls-ring-native"
    ),
    not(feature = "native-tls")
))]
use std::sync::Arc;
#[cfg(any(
    feature = "rustls-aws-lc-webpki",
    feature = "rustls-ring-webpki",
    feature = "rustls-aws-lc-native",
    feature = "rustls-ring-native",
    feature = "native-tls"
))]
use std::sync::OnceLock;
use std::time::Duration;
use url::Url;
#[cfg(all(
    any(feature = "rustls-aws-lc-webpki", feature = "rustls-ring-webpki"),
    not(feature = "native-tls"),
    not(feature = "rustls-aws-lc-native"),
    not(feature = "rustls-ring-native"),
))]
use webpki_roots::TLS_SERVER_ROOTS;

/// An HTTP client.
///
/// It aims at following the basic concepts of the [Web Fetch standard](https://fetch.spec.whatwg.org/) without the bits specific to web browsers (context, CORS...).
///
/// HTTPS is supported behind the disabled by default features.
/// To enable it you need to enable one of the following features:
///
/// * `native-tls` to use the current system native implementation.
/// * `rustls-ring-webpki` to use [Rustls](https://github.com/rustls/rustls) with
///   the [Ring](https://github.com/briansmith/ring) cryptographic library and
///   the [Common CA Database](https://www.ccadb.org/).
/// * `rustls-ring-native` to use [Rustls](https://github.com/rustls/rustls) with
///   the [Ring](https://github.com/briansmith/ring) cryptographic library and the host certificates.
/// * `rustls-aws-lc-webpki` to use [Rustls](https://github.com/rustls/rustls) with
///   the [AWS Libcrypto for Rust](https://github.com/aws/aws-lc-rs) and
///   the [Common CA Database](https://www.ccadb.org/).
/// * `rustls-aws-lc-native` to use [Rustls](https://github.com/rustls/rustls) with
///   the [AWS Libcrypto for Rust](https://github.com/aws/aws-lc-rs) and the host certificates.
///
/// If the `flate2` feature is enabled, the client will automatically decode `gzip` and `deflate` content-encodings.
/// Decoded responses omit the original `Content-Encoding` and `Content-Length` fields.
/// Range requests use `Accept-Encoding: identity`, overriding any caller-supplied value.
///
/// The client does not follow redirections by default. Use [`Client::with_redirection_limit`] to set a limit to the number of consecutive redirections the server should follow.
///
/// Requests on the same client share a connection pool.
///
/// The client learns [HSTS](https://www.rfc-editor.org/rfc/rfc6797) policies from HTTPS responses
/// and keeps them in memory for the lifetime of the client.
///
/// ```
/// use http::header::CONTENT_TYPE;
/// use oxhttp::model::{HeaderName, Method, Request, StatusCode};
/// use oxhttp::Client;
/// use std::io::Read;
///
/// let client = Client::new();
/// let response = client.request(
///     Request::builder()
///         .uri("http://example.com")
///         .body(std::io::empty())?,
/// )?;
/// assert_eq!(response.status(), StatusCode::OK);
/// assert_eq!(
///     response.headers()["content-type"],
///     "text/html; charset=utf-8"
/// );
/// let body = response.into_body().to_string()?;
/// # Result::<_,Box<dyn std::error::Error>>::Ok(())
/// ```
#[derive(Default)]
pub struct Client {
    pool: Pool,
    hsts: Hsts,
    timeout: Option<Duration>,
    user_agent: Option<HeaderValue>,
    redirection_limit: usize,
}

impl Client {
    #[inline]
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets the timeout for pool acquisition, connecting, and individual I/O operations.
    #[inline]
    pub fn with_global_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    /// Sets the default value for the [`User-Agent`](https://httpwg.org/http-core/draft-ietf-httpbis-semantics-latest.html#field.user-agent) header.
    #[inline]
    pub fn with_user_agent(
        mut self,
        user_agent: impl Into<String>,
    ) -> std::result::Result<Self, InvalidHeaderValue> {
        self.user_agent = Some(HeaderValue::try_from(user_agent.into())?);
        Ok(self)
    }

    /// Sets the maximum number of redirects to follow.
    /// With the default limit of zero, the client returns redirect responses to the caller.
    /// Redirects that preserve the body can replay up to 64 KiB.
    #[inline]
    pub fn with_redirection_limit(mut self, limit: usize) -> Self {
        self.redirection_limit = limit;
        self
    }

    /// Sends a request and returns its response with a streaming body.
    ///
    /// A supplied `Referer` uses the strict-origin-when-cross-origin policy by default.
    /// Redirect responses can set the policy for subsequent requests with `Referrer-Policy`.
    /// HTTPS referrers are always omitted from unsecured HTTP requests.
    pub fn request(
        &self,
        request: Request<impl BodySource>,
    ) -> Result<Response<ReceivedResponseBody>> {
        if request.method() == Method::TRACE {
            return Err(unsupported_error("TRACE requests are not supported"));
        }
        if request.method() == Method::CONNECT {
            return Err(unsupported_error("CONNECT tunnels are not supported"));
        }
        let (mut parts, body) = request.into_parts();
        if let Some(value) = take_url_basic_auth(&mut parts.uri)? {
            parts.headers.entry(AUTHORIZATION).or_insert(value);
        }
        parts.uri = self.hsts.upgrade(parts.uri)?;
        let mut referrer = Referrer::new(&mut parts);
        let mut body = Some(RedirectBody::new(body, self.redirection_limit > 0));
        let mut redirects_left = self.redirection_limit;
        let mut empty = std::io::empty();
        loop {
            referrer.apply(&mut parts);
            let request_body: &mut dyn BodySource = if let Some(body) = &mut body {
                body
            } else {
                &mut empty
            };
            let mut request = Request::from_parts(parts, request_body);
            let response = self.single_request(&mut request)?;
            self.hsts.learn(request.uri(), response.headers());
            let Some(location) = response
                .headers()
                .get(LOCATION)
                .filter(|_| self.redirection_limit > 0 && is_redirect(response.status()))
            else {
                return Ok(response);
            };
            let rewrite_to_get = match response.status() {
                StatusCode::MOVED_PERMANENTLY | StatusCode::FOUND => {
                    request.method() == Method::POST
                }
                StatusCode::SEE_OTHER => !matches!(*request.method(), Method::GET | Method::HEAD),
                _ => false,
            };
            let location = location.to_str().map_err(invalid_data_error)?;
            let uri = join_urls(request.uri(), location)?;
            if redirects_left == 0 {
                return Err(Error::other(format!(
                    "The server exceeded the redirect limit of {}. The latest redirection target is {uri}",
                    self.redirection_limit
                )));
            }
            redirects_left -= 1;
            referrer.update_policy(response.headers());
            (parts, _) = request.into_parts();
            let uri = self.hsts.upgrade(uri)?;
            if Origin::from_uri(&parts.uri)? != Origin::from_uri(&uri)? {
                parts.headers.remove(COOKIE);
                parts.headers.remove(AUTHORIZATION);
            }
            if rewrite_to_get {
                parts.method = Method::GET;
                body = None;
                for name in [
                    CONTENT_ENCODING,
                    CONTENT_LANGUAGE,
                    CONTENT_LOCATION,
                    CONTENT_TYPE,
                ] {
                    parts.headers.remove(name);
                }
            } else if let Some(body) = &mut body {
                body.rewind()?;
            }
            parts.uri = uri;
            parts.version = Version::default();
            parts.extensions.clear();
        }
    }

    fn single_request(
        &self,
        request: &mut Request<impl BodySource>,
    ) -> Result<Response<ReceivedResponseBody>> {
        let version = request.version();
        if !matches!(version, Version::HTTP_10 | Version::HTTP_11) {
            return Err(invalid_input_error(format!(
                "Unsupported HTTP version {version:?}"
            )));
        }
        if version == Version::HTTP_10
            && matches!(request.body().framing(), BodyFraming::Chunked { .. })
        {
            return Err(invalid_input_error(
                "HTTP/1.0 requests require a known body length",
            ));
        }
        let close = has_connection_token(request.headers(), "close");
        let keep_alive = version == Version::HTTP_11 && !close;
        let headers = request.headers_mut();
        // Strip unsupported request fields and fields managed by the client.
        for name in [
            ACCEPT_CHARSET,
            ACCESS_CONTROL_ALLOW_METHODS,
            ACCESS_CONTROL_REQUEST_HEADERS,
            CONTENT_LENGTH,
            DATE,
            EXPECT,
            HOST,
            ORIGIN,
            PROXY_AUTHORIZATION,
            TE,
            TRANSFER_ENCODING,
            UPGRADE,
            VIA,
        ] {
            headers.remove(name);
        }
        headers.remove("keep-alive");
        if close {
            headers.insert(CONNECTION, HeaderValue::from_static("close"));
        } else {
            headers.remove(CONNECTION);
        }
        if let Some(user_agent) = &self.user_agent {
            headers
                .entry(USER_AGENT)
                .or_insert_with(|| user_agent.clone());
        }
        if headers.contains_key(RANGE) {
            headers.insert(ACCEPT_ENCODING, HeaderValue::from_static("identity"));
        } else if cfg!(feature = "flate2") {
            headers
                .entry(ACCEPT_ENCODING)
                .or_insert_with(|| HeaderValue::from_static("gzip,deflate"));
        }

        let mut retried = false;
        loop {
            let origin = Origin::from_uri(request.uri())?;
            let mut lease = self.pool.acquire(&origin, self.timeout)?;
            let reused = lease.prepare(self.timeout, || self.open_connection(&origin))?;
            // A streaming request body cannot be replayed after an ambiguous failure.
            let retry = reused
                && !retried
                && request.method().is_idempotent()
                && matches!(request.body().framing(), BodyFraming::Fixed(0));
            let result = self.send_on_connection(request, lease, keep_alive);
            if retry
                && result.as_ref().is_err_and(|error| {
                    matches!(
                        error.kind(),
                        ErrorKind::BrokenPipe
                            | ErrorKind::ConnectionAborted
                            | ErrorKind::ConnectionReset
                            | ErrorKind::NotConnected
                            | ErrorKind::UnexpectedEof
                    )
                })
            {
                retried = true;
            } else {
                return result;
            }
        }
    }

    fn send_on_connection(
        &self,
        request: &mut Request<impl BodySource>,
        mut lease: Lease,
        keep_alive: bool,
    ) -> Result<Response<ReceivedResponseBody>> {
        let (head, finished) = send_request(request, lease.reader_mut().unwrap(), self.timeout)?;
        decode_response(head, lease, request.method(), keep_alive && finished)
    }

    fn open_connection(&self, origin: &Origin<'_>) -> Result<ConnectionReader> {
        let stream = self.connect_tcp(origin)?;
        if !origin.secure {
            return Ok(ConnectionReader::from_tcp(stream));
        }
        #[cfg(feature = "native-tls")]
        return native_tls_connector()?
            .connect(&origin.host, stream)
            .map(ConnectionReader::from_tls)
            .map_err(Error::other);
        #[cfg(all(
            any(
                feature = "rustls-aws-lc-webpki",
                feature = "rustls-ring-webpki",
                feature = "rustls-aws-lc-native",
                feature = "rustls-ring-native"
            ),
            not(feature = "native-tls")
        ))]
        {
            let server_name = ServerName::try_from(origin.host.as_ref())
                .map_err(invalid_input_error)?
                .to_owned();
            let connection = ClientConnection::new(Arc::clone(rustls_config()?), server_name)
                .map_err(Error::other)?;
            return Ok(ConnectionReader::from_tls(
                rustls_reader::RustlsReader::new(StreamOwned::new(connection, stream)),
            ));
        }
        #[cfg(not(any(
            feature = "native-tls",
            feature = "rustls-aws-lc-webpki",
            feature = "rustls-ring-webpki",
            feature = "rustls-aws-lc-native",
            feature = "rustls-ring-native"
        )))]
        Err(https_disabled())
    }

    fn connect_tcp(&self, origin: &Origin<'_>) -> Result<TcpStream> {
        let addresses = (origin.host.as_ref(), origin.port);
        let stream = if let Some(timeout) = self.timeout {
            Self::connect_timeout(addresses.to_socket_addrs()?, timeout)
        } else {
            TcpStream::connect(addresses)
        }?;
        stream.set_read_timeout(self.timeout)?;
        stream.set_write_timeout(self.timeout)?;
        stream.set_nodelay(true)?;
        Ok(stream)
    }

    fn connect_timeout(
        addresses: impl Iterator<Item = SocketAddr>,
        timeout: Duration,
    ) -> Result<TcpStream> {
        let mut error = Error::new(
            ErrorKind::InvalidInput,
            "Not able to resolve the provide addresses",
        );
        for address in addresses {
            match TcpStream::connect_timeout(&address, timeout) {
                Ok(stream) => return Ok(stream),
                Err(e) => error = e,
            }
        }
        Err(error)
    }
}

// Bad ports https://fetch.spec.whatwg.org/#bad-port
// Should be sorted
const BAD_PORTS: [u16; 83] = [
    0, 1, 7, 9, 11, 13, 15, 17, 19, 20, 21, 22, 23, 25, 37, 42, 43, 53, 69, 77, 79, 87, 95, 101,
    102, 103, 104, 109, 110, 111, 113, 115, 117, 119, 123, 135, 137, 139, 143, 161, 179, 389, 427,
    465, 512, 513, 514, 515, 526, 530, 531, 532, 540, 548, 554, 556, 563, 587, 601, 636, 989, 990,
    993, 995, 1719, 1720, 1723, 2049, 3659, 4045, 4190, 5060, 5061, 6000, 6566, 6665, 6666, 6667,
    6668, 6669, 6679, 6697, 10080,
];

impl<'a> Origin<'a> {
    fn from_uri(uri: &'a Uri) -> Result<Self> {
        let secure = match uri.scheme() {
            Some(scheme) if *scheme == Scheme::HTTP => false,
            Some(scheme) if *scheme == Scheme::HTTPS => true,
            Some(scheme) => {
                return Err(invalid_input_error(format!(
                    "Not supported URL scheme: {scheme}"
                )))
            }
            None => {
                return Err(invalid_input_error(format!(
                    "A URI scheme must be set, found {uri}"
                )))
            }
        };
        #[cfg(not(any(
            feature = "native-tls",
            feature = "rustls-aws-lc-webpki",
            feature = "rustls-ring-webpki",
            feature = "rustls-aws-lc-native",
            feature = "rustls-ring-native"
        )))]
        if secure {
            return Err(https_disabled());
        }
        let authority = uri
            .authority()
            .ok_or_else(|| invalid_input_error(format!("No host in request URL {uri}")))?;
        if authority.as_str().contains('@') {
            return Err(invalid_input_error(
                "Username and password are not allowed in HTTP URLs",
            ));
        }
        let uri_host = authority.host();
        let host = if let Some(ip) = uri_host
            .strip_prefix('[')
            .and_then(|host| host.strip_suffix(']'))
        {
            Cow::Owned(
                ip.parse::<Ipv6Addr>()
                    .map_err(invalid_input_error)?
                    .to_string(),
            )
        } else if uri_host.bytes().any(|byte| byte.is_ascii_uppercase()) {
            Cow::Owned(uri_host.to_ascii_lowercase())
        } else {
            Cow::Borrowed(uri_host)
        };
        let port = if authority.as_str() == uri_host {
            if secure {
                443
            } else {
                80
            }
        } else {
            authority
                .port_u16()
                .ok_or_else(|| invalid_input_error("Invalid port in request URL"))?
        };
        if BAD_PORTS.binary_search(&port).is_ok() {
            return Err(invalid_input_error(format!(
                "The port {port} is not allowed for HTTP(S)"
            )));
        }
        Ok(Self { secure, host, port })
    }
}

#[cfg(not(any(
    feature = "native-tls",
    feature = "rustls-aws-lc-webpki",
    feature = "rustls-ring-webpki",
    feature = "rustls-aws-lc-native",
    feature = "rustls-ring-native"
)))]
fn https_disabled() -> Error {
    invalid_input_error("HTTPS requires a TLS feature of the oxhttp crate")
}

#[cfg(feature = "native-tls")]
fn native_tls_connector() -> Result<&'static TlsConnector> {
    static CONNECTOR: OnceLock<Result<TlsConnector>> = OnceLock::new();
    CONNECTOR
        .get_or_init(|| TlsConnector::new().map_err(Error::other))
        .as_ref()
        .map_err(|error| Error::new(error.kind(), error.to_string()))
}

#[cfg(all(
    any(
        feature = "rustls-aws-lc-webpki",
        feature = "rustls-ring-webpki",
        feature = "rustls-aws-lc-native",
        feature = "rustls-ring-native"
    ),
    not(feature = "native-tls")
))]
fn rustls_config() -> Result<&'static Arc<ClientConfig>> {
    static CONFIG: OnceLock<std::result::Result<Arc<ClientConfig>, rustls::Error>> =
        OnceLock::new();
    CONFIG
        .get_or_init(|| {
            #[cfg(any(feature = "rustls-aws-lc-native", feature = "rustls-aws-lc-webpki"))]
            use rustls::crypto::aws_lc_rs::default_provider;
            #[cfg(not(any(
                feature = "rustls-aws-lc-native",
                feature = "rustls-aws-lc-webpki"
            )))]
            #[allow(deprecated)]
            use rustls::crypto::ring::default_provider;

            // Keep using the Ring provider API available in older Rustls releases.
            #[allow(deprecated)]
            let provider = CryptoProvider::get_default()
                .cloned()
                .unwrap_or_else(|| Arc::new(default_provider()));
            let builder = ClientConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()?;
            #[cfg(any(feature = "rustls-aws-lc-native", feature = "rustls-ring-native"))]
            let builder = builder.with_platform_verifier()?;
            #[cfg(not(any(feature = "rustls-aws-lc-native", feature = "rustls-ring-native")))]
            let builder = builder.with_root_certificates(RootCertStore {
                roots: TLS_SERVER_ROOTS.to_vec(),
            });
            Ok(Arc::new(builder.with_no_client_auth()))
        })
        .as_ref()
        .map_err(|error| Error::other(error.clone()))
}

fn take_url_basic_auth(uri: &mut Uri) -> Result<Option<HeaderValue>> {
    let Some((userinfo, authority)) = uri
        .authority()
        .and_then(|authority| authority.as_str().rsplit_once('@'))
    else {
        return Ok(None);
    };
    let (username, password) = userinfo.split_once(':').unwrap_or((userinfo, ""));
    let mut credentials: Vec<u8> = percent_decode_str(username).collect();
    if credentials.contains(&b':') {
        return Err(invalid_input_error(
            "A Basic auth username cannot contain a colon",
        ));
    }
    credentials.push(b':');
    credentials.extend(percent_decode_str(password));
    if credentials.iter().any(u8::is_ascii_control) {
        return Err(invalid_input_error(
            "Basic auth credentials cannot contain ASCII control characters",
        ));
    }
    let authority = authority.parse().map_err(invalid_input_error)?;
    let mut parts = take(uri).into_parts();
    parts.authority = Some(authority);
    *uri = Uri::from_parts(parts).map_err(invalid_input_error)?;

    let mut value = String::from("Basic ");
    STANDARD.encode_string(credentials, &mut value);
    let mut value = HeaderValue::try_from(value).map_err(invalid_input_error)?;
    value.set_sensitive(true);
    Ok(Some(value))
}

fn join_urls(base: &Uri, relative: &str) -> Result<Uri> {
    let target = Url::parse(&base.to_string())
        .map_err(invalid_input_error)?
        .join(relative)
        .map_err(invalid_data_error)?;
    if !target.username().is_empty() || target.password().is_some() {
        return Err(invalid_data_error("Redirect URL contains credentials"));
    }
    Uri::try_from(target.to_string()).map_err(invalid_data_error)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::header::REFERER;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::thread;

    #[test]
    fn rejects_disallowed_urls() {
        let client = Client::new();
        for uri in ["http://example.com:22", "file://example.com/not_existing"] {
            assert_eq!(
                client.request(request(uri)).unwrap_err().kind(),
                ErrorKind::InvalidInput
            );
        }
    }

    #[test]
    fn blocks_fetch_ports() {
        assert!(BAD_PORTS.windows(2).all(|pair| pair[0] < pair[1]));
        for port in [0, 4190, 6679] {
            let uri = format!("http://localhost:{port}/").parse().unwrap();
            assert!(Origin::from_uri(&uri).is_err_and(|error| {
                error.kind() == ErrorKind::InvalidInput
                    && error.to_string() == format!("The port {port} is not allowed for HTTP(S)")
            }));
        }
    }

    #[cfg(any(
        feature = "rustls-aws-lc-webpki",
        feature = "rustls-ring-webpki",
        feature = "rustls-aws-lc-native",
        feature = "rustls-ring-native",
        feature = "native-tls"
    ))]
    #[test]
    fn test_https_get_ok() -> Result<()> {
        let client = Client::new().with_global_timeout(TIMEOUT);
        let response = client.request(request("https://example.com"))?;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()["content-type"],
            "text/html; charset=utf-8"
        );
        Ok(())
    }

    #[cfg(all(
        not(feature = "native-tls"),
        any(feature = "rustls-ring-native", feature = "rustls-ring-webpki"),
        any(feature = "rustls-aws-lc-native", feature = "rustls-aws-lc-webpki")
    ))]
    #[test]
    fn configures_rustls_with_both_providers_enabled() -> Result<()> {
        rustls_config()?;
        Ok(())
    }

    #[cfg(not(any(
        feature = "rustls-aws-lc-webpki",
        feature = "rustls-ring-webpki",
        feature = "rustls-aws-lc-native",
        feature = "rustls-ring-native",
        feature = "native-tls"
    )))]
    #[test]
    fn test_https_get_err() {
        let error = Client::new()
            .request(request("https://example.com"))
            .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidInput);
    }

    const TIMEOUT: Duration = Duration::from_secs(3);

    fn accept(listener: &TcpListener) -> Result<BufReader<TcpStream>> {
        let (stream, _) = listener.accept()?;
        stream.set_read_timeout(Some(TIMEOUT))?;
        Ok(BufReader::new(stream))
    }

    fn read_head(reader: &mut BufReader<TcpStream>) -> Result<String> {
        let mut head = String::new();
        loop {
            let previous = head.len();
            match reader.read_line(&mut head)? {
                0 => return Err(ErrorKind::UnexpectedEof.into()),
                2 if &head[previous..] == "\r\n" => return Ok(head),
                _ => {}
            }
        }
    }

    fn request(uri: &str) -> Request<std::io::Empty> {
        Request::builder().uri(uri).body(std::io::empty()).unwrap()
    }

    struct Upload(std::io::Take<std::io::Repeat>);

    impl Read for Upload {
        fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
            self.0.read(buf)
        }
    }

    impl BodySource for Upload {
        fn framing(&self) -> BodyFraming<'_> {
            BodyFraming::Fixed(self.0.limit())
        }
    }

    #[test]
    fn stops_upload_on_early_final_response() -> Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let uri = format!("http://{}/", listener.local_addr()?);
        let peer = thread::spawn(move || -> Result<()> {
            let mut reader = accept(&listener)?;
            read_head(&mut reader)?;
            reader.read_exact(&mut [0])?;
            reader
                .get_mut()
                .write_all(b"HTTP/1.1 103 Early Hints\r\n\r\nHTTP/1.1 413 Content Too Large\r\n")?;
            reader.get_mut().write_all(b"Content-Length: 4\r\n\r\n")?;
            // The client must stop the upload before attempting to read this body.
            std::io::copy(&mut reader, &mut std::io::sink())?;
            reader.get_mut().write_all(b"stop")
        });
        let mut upload = Upload(std::io::repeat(b'x').take(128 * 1024 * 1024));
        let response = Client::new()
            .with_global_timeout(TIMEOUT)
            .request(Request::post(uri).body(&mut upload).unwrap())?;
        assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(response.into_body().to_string()?, "stop");
        assert!(upload.0.limit() > 0);
        peer.join().unwrap()
    }

    #[test]
    fn stops_upload_before_following_an_early_redirect() -> Result<()> {
        const UPLOAD_LENGTH: u64 = 128 * 1024 * 1024;
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let uri = format!("http://{}/", listener.local_addr()?);
        let peer = thread::spawn(move || -> Result<()> {
            let mut reader = accept(&listener)?;
            assert!(read_head(&mut reader)?.starts_with("POST / HTTP/1.1\r\n"));
            reader.read_exact(&mut [0])?;
            reader.get_mut().write_all(
                b"HTTP/1.1 303 See Other\r\nLocation: /next\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
            )?;
            let remaining = std::io::copy(&mut reader, &mut std::io::sink())?;
            assert!(1 + remaining < UPLOAD_LENGTH);

            let mut reader = accept(&listener)?;
            let head = read_head(&mut reader)?;
            assert!(head.starts_with("GET /next HTTP/1.1\r\n"));
            assert!(!head.contains("\r\ncontent-length:"));
            reader
                .get_mut()
                .write_all(b"HTTP/1.1 204 No Content\r\n\r\n")
        });
        let upload = Upload(std::io::repeat(b'x').take(UPLOAD_LENGTH));
        let response = Client::new()
            .with_global_timeout(TIMEOUT)
            .with_redirection_limit(1)
            .request(Request::post(uri).body(upload).unwrap())?;
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        peer.join().unwrap()
    }

    #[test]
    fn redirects_follow_fetch_method_and_body_rules() -> Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let uri = format!("http://{}/", listener.local_addr()?);
        let body_headers = [
            ("content-encoding", "gzip"),
            ("content-language", "en"),
            ("content-location", "/representation"),
            ("content-type", "application/octet-stream"),
        ];
        let cases = [
            (301, "POST", b"body".as_slice(), Some("GET")),
            (302, "DELETE", b"body".as_slice(), Some("DELETE")),
            (303, "PUT", b"body".as_slice(), Some("GET")),
            (303, "HEAD", b"".as_slice(), Some("HEAD")),
            (307, "POST", b"body".as_slice(), Some("POST")),
            (308, "PATCH", b"body".as_slice(), Some("PATCH")),
            (302, "POST", b"body".as_slice(), None),
        ];
        let server = thread::spawn(move || -> Result<()> {
            for (status, method, body, redirected_method) in cases {
                let mut reader = accept(&listener)?;
                assert!(read_head(&mut reader)?.starts_with(&format!("{method} / HTTP/1.1\r\n")));
                let mut received = vec![0; body.len()];
                reader.read_exact(&mut received)?;
                assert_eq!(received, body);
                let redirect_body = if redirected_method.is_some() {
                    ""
                } else {
                    "redirect response"
                };
                write!(
                    reader.get_mut(),
                    "HTTP/1.1 {status} Redirect\r\nLocation: /next\r\nContent-Length: {}\r\n\r\n{redirect_body}",
                    redirect_body.len()
                )?;
                let Some(redirected_method) = redirected_method else {
                    continue;
                };
                let head = read_head(&mut reader)?;
                assert!(head.starts_with(&format!("{redirected_method} /next HTTP/1.1\r\n")));
                let preserves_body = method == redirected_method;
                for (name, value) in body_headers {
                    assert_eq!(
                        head.contains(&format!("\r\n{name}: {value}\r\n")),
                        preserves_body
                    );
                }
                if preserves_body {
                    received.fill(0);
                    reader.read_exact(&mut received)?;
                    assert_eq!(received, body);
                } else {
                    assert!(!head.contains("\r\ncontent-length:"));
                }
                reader
                    .get_mut()
                    .write_all(b"HTTP/1.1 204 No Content\r\n\r\n")?;
            }
            Ok(())
        });
        for (status, method, body, redirected_method) in cases {
            let mut client = Client::new().with_global_timeout(TIMEOUT);
            if redirected_method.is_some() {
                client = client.with_redirection_limit(1);
            }
            let mut request = Request::builder().method(method).uri(&uri);
            for (name, value) in body_headers {
                request = request.header(name, value);
            }
            let response = client.request(request.body(body).unwrap())?;
            if redirected_method.is_some() {
                assert_eq!(response.status(), StatusCode::NO_CONTENT);
            } else {
                assert_eq!(response.status().as_u16(), status);
                assert_eq!(response.headers()[LOCATION], "/next");
                assert_eq!(response.into_body().to_string()?, "redirect response");
            }
        }
        server.join().unwrap()
    }

    #[test]
    fn client_prepares_managed_request_headers() -> Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let address = listener.local_addr()?;
        let server = thread::spawn(move || -> Result<()> {
            let mut reader = accept(&listener)?;
            let head = read_head(&mut reader)?;
            assert!(head.contains(&format!("\r\nhost: {address}\r\n")));
            assert!(head.contains("\r\nconnection: close\r\n"));
            assert!(head.contains("\r\ncontent-length: 4\r\n"));
            assert!(!head.contains("placeholder"));
            assert!(!head.contains("\r\nexpect:"));
            assert!(!head.contains("\r\nproxy-authorization:"));
            assert!(!head.contains("\r\ntransfer-encoding:"));
            reader
                .get_mut()
                .write_all(b"HTTP/1.1 103 Early Hints\r\n\r\n")?;
            let mut body = [0; 4];
            reader.read_exact(&mut body)?;
            assert_eq!(body, *b"test");
            reader
                .get_mut()
                .write_all(b"HTTP/1.1 204 No Content\r\n\r\n")
        });
        let request = Request::post(format!("http://{address}/"))
            .header(HOST, "placeholder")
            .header(CONNECTION, "keep-alive, close")
            .header(CONTENT_LENGTH, "0")
            .header(TRANSFER_ENCODING, "chunked")
            .header(EXPECT, "100-continue")
            .header(PROXY_AUTHORIZATION, "test")
            .body(b"test".as_slice())
            .unwrap();
        let client = Client::new().with_global_timeout(TIMEOUT);
        assert_eq!(client.request(request)?.status(), StatusCode::NO_CONTENT);
        server.join().unwrap()
    }

    #[test]
    fn sends_accept_encoding_and_requests_identity_for_ranges() -> Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let uri = format!("http://{}/", listener.local_addr()?);
        let default: &[&str] = if cfg!(feature = "flate2") {
            &["gzip,deflate"]
        } else {
            &[]
        };
        let cases: [(bool, &[&str], &[&str]); 5] = [
            (false, &[], default),
            (false, &["br", "gzip;q=0"], &["br", "gzip;q=0"]),
            (false, &[""], &[""]),
            (true, &[], &["identity"]),
            (true, &["gzip", "identity;q=0"], &["identity"]),
        ];
        let server = thread::spawn(move || -> Result<()> {
            let mut reader = accept(&listener)?;
            for (range, _, expected) in cases {
                let head = read_head(&mut reader)?;
                let encodings: Vec<_> = head
                    .lines()
                    .filter_map(|line| line.strip_prefix("accept-encoding: "))
                    .collect();
                assert_eq!(encodings, expected);
                assert_eq!(head.contains("\r\nrange: bytes=0-3\r\n"), range);
                reader
                    .get_mut()
                    .write_all(b"HTTP/1.1 204 No Content\r\n\r\n")?;
            }
            Ok(())
        });

        let client = Client::new().with_global_timeout(TIMEOUT);
        for (range, supplied, _) in cases {
            let mut request = request(&uri);
            if range {
                request
                    .headers_mut()
                    .insert(RANGE, HeaderValue::from_static("bytes=0-3"));
            }
            for value in supplied {
                request
                    .headers_mut()
                    .append(ACCEPT_ENCODING, HeaderValue::from_static(value));
            }
            assert_eq!(client.request(request)?.status(), StatusCode::NO_CONTENT);
        }
        server.join().unwrap()
    }

    #[test]
    fn cross_origin_redirect_drops_credentials_and_keeps_referer() -> Result<()> {
        let origin = TcpListener::bind("127.0.0.1:0")?;
        let target = TcpListener::bind("127.0.0.1:0")?;
        let address = origin.local_addr()?;
        let uri = format!("http://Aladdin:open%20sesame@{address}/start/page");
        let target_address = target.local_addr()?;
        let cookie = "session=test";
        let credentials = [
            ("authorization", "Basic QWxhZGRpbjpvcGVuIHNlc2FtZQ=="),
            ("cookie", cookie),
        ];
        let server = thread::spawn(move || -> Result<()> {
            let mut read = accept(&origin)?;
            for (location, policy, referrer_path) in [
                (
                    "/private".to_owned(),
                    "origin, future-policy",
                    "start/source",
                ),
                (format!("http://{target_address}/"), "unsafe-url", ""),
            ] {
                let head = read_head(&mut read)?;
                assert!(head.contains(&format!(
                    "\r\nreferer: http://{address}/{referrer_path}\r\n"
                )));
                for (name, value) in credentials {
                    assert!(head.contains(&format!("\r\n{name}: {value}\r\n")));
                }
                write!(
                    read.get_mut(),
                    "HTTP/1.1 302 Found\r\nLocation: {location}\r\nReferrer-Policy: no-referrer\r\nReferrer-Policy: {policy}\r\nContent-Length: 0\r\n\r\n"
                )?;
            }
            let mut read = accept(&target)?;
            let head = read_head(&mut read)?;
            assert!(head.contains(&format!("\r\nreferer: http://{address}/\r\n")));
            for (name, _) in credentials {
                assert!(!head.contains(&format!("\r\n{name}:")));
            }
            read.get_mut().write_all(b"HTTP/1.1 204 No Content\r\n\r\n")
        });
        let mut request = request(&uri);
        request
            .headers_mut()
            .insert(COOKIE, HeaderValue::from_static(cookie));
        request
            .headers_mut()
            .insert(REFERER, HeaderValue::from_static("source#fragment"));
        let response = Client::new()
            .with_global_timeout(TIMEOUT)
            .with_redirection_limit(2)
            .request(request)?;
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        server.join().unwrap()
    }

    #[test]
    fn basic_auth_rejects_invalid_credentials() {
        for uri in [
            "http://a%3Ab:secret@example.com/",
            "http://a:secret%7F@example.com/",
        ] {
            let error = take_url_basic_auth(&mut uri.parse().unwrap()).unwrap_err();
            assert_eq!(error.kind(), ErrorKind::InvalidInput);
        }
    }

    #[test]
    fn http1_reuses_fixed_chunked_and_bodyless_responses() -> Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let address = listener.local_addr()?;
        let uri = format!("http://{address}/");
        let server = thread::spawn(move || -> Result<()> {
            let mut read = accept(&listener)?;
            let head = read_head(&mut read)?;
            assert!(head.starts_with("GET / HTTP/1.1\r\n"));
            assert!(head.contains(&format!("host: {address}\r\n")));
            assert!(head.contains("user-agent: OxHTTP/1.0\r\n"));
            read.get_mut().write_all(
                b"HTTP/1.1 302 Found\r\nLocation: /fixed\r\nContent-Length: 0\r\n\r\n",
            )?;
            for (method, response) in [
                ("GET /fixed ", b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\none".as_slice()),
                ("GET", b"HTTP/1.1 103 Early Hints\r\n\r\nHTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\ntwo\r\n0\r\nX-Test: yes\r\n\r\n"),
                ("HEAD", b"HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nContent-Length: 900\r\n\r\n"),
                ("GET", b"HTTP/1.1 204 No Content\r\n\r\n"),
                ("GET", b"HTTP/1.1 404 Not Found\r\nConnection: close\r\n\r\nbye"),
            ] {
                assert!(read_head(&mut read)?.starts_with(method));
                read.get_mut().write_all(response)?;
            }
            Ok(())
        });
        let client = Client::new()
            .with_global_timeout(TIMEOUT)
            .with_redirection_limit(1)
            .with_user_agent("OxHTTP/1.0")
            .unwrap();
        let first = client.request(request(&uri))?.into_body();
        assert_eq!(first.to_string()?, "one");
        let mut second = client.request(request(&uri))?.into_body();
        let mut data = String::new();
        second.read_to_string(&mut data)?;
        assert_eq!(data, "two");
        assert_eq!(second.trailers().unwrap()["x-test"], "yes");

        let mut head = request(&uri);
        *head.method_mut() = Method::HEAD;
        let third = client.request(head)?;
        assert_eq!(third.body().len(), Some(0));
        assert_eq!(third.headers()[CONTENT_ENCODING], "gzip");
        assert_eq!(third.headers()[CONTENT_LENGTH], "900");
        assert_eq!(
            client.request(request(&uri))?.status(),
            StatusCode::NO_CONTENT
        );
        let last = client.request(request(&uri))?;
        assert_eq!(last.status(), StatusCode::NOT_FOUND);
        assert_eq!(last.body().len(), None);
        assert_eq!(last.into_body().to_string()?, "bye");
        server.join().unwrap()
    }

    #[test]
    fn retries_lost_reused_http1_response_only_for_idempotent_request() -> Result<()> {
        for (method, retry) in [(Method::GET, true), (Method::POST, false)] {
            let listener = TcpListener::bind("127.0.0.1:0")?;
            let uri = format!("http://{}/", listener.local_addr()?);
            let server = thread::spawn(move || -> Result<()> {
                let mut read = accept(&listener)?;
                read_head(&mut read)?;
                read.get_mut()
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")?;
                read_head(&mut read)?;
                drop(read);
                if retry {
                    let mut read = accept(&listener)?;
                    read_head(&mut read)?;
                    read.get_mut()
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")?;
                }
                Ok(())
            });
            let client = Client::new().with_global_timeout(TIMEOUT);
            drop(client.request(request(&uri))?);
            let mut second = request(&uri);
            *second.method_mut() = method;
            assert_eq!(client.request(second).is_ok(), retry);
            server.join().unwrap()?;
        }
        Ok(())
    }
}
