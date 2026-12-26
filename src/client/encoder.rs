use crate::io::encoder::{
    encode_body_head, encode_header, encode_headers, serialize_version, BodyEncoding,
};
use crate::model::header::{HOST, TRAILER};
use crate::model::{BodySource, HeaderValue, Method, Request};
use crate::utils::invalid_input_error;
use std::io::{Result, Write};

pub(super) fn encode_request_head(
    request: &Request<impl BodySource>,
    writer: &mut impl Write,
) -> Result<BodyEncoding> {
    let host = request
        .uri()
        .host()
        .ok_or_else(|| invalid_input_error("No host provided"))?;
    let host = if let Some(port) = request.uri().port() {
        HeaderValue::try_from(format!("{host}:{port}"))
    } else {
        HeaderValue::from_str(host)
    }
    .map_err(invalid_input_error)?;
    let version_str = serialize_version(request.version())?;

    if let Some(query) = request.uri().query() {
        write!(
            writer,
            "{} {}?{query} {version_str}\r\n",
            request.method(),
            request.uri().path()
        )?;
    } else {
        write!(
            writer,
            "{} {} {version_str}\r\n",
            request.method(),
            request.uri().path(),
        )?;
    }

    encode_header(&HOST, &host, writer)?;
    let headers = request.headers();
    encode_headers(headers.iter().filter(|&(name, _)| *name != TRAILER), writer)?;
    let must_include_body = matches!(
        *request.method(),
        Method::POST | Method::PUT | Method::PATCH | Method::QUERY
    );
    encode_body_head(request.body(), headers, writer, must_include_body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::Client;
    use crate::io::encoder::encode_body_content;
    use crate::model::header::{ACCEPT, ACCEPT_ENCODING, AUTHORIZATION, CONTENT_TYPE, TRAILER};
    use crate::model::{BodyFraming, HeaderMap, HeaderValue, StatusCode, Version};
    use std::io::{empty, Cursor, ErrorKind, Read, Write};
    use std::net::{Ipv4Addr, TcpListener};
    use std::str;
    use std::time::Duration;

    fn encode_request(request: &mut Request<impl BodySource>) -> Result<Vec<u8>> {
        let mut bytes = Vec::new();
        let framing = encode_request_head(request, &mut bytes)?;
        encode_body_content(request.body_mut(), &mut bytes, framing)?;
        Ok(bytes)
    }

    #[test]
    fn encode_get_request() -> Result<()> {
        let mut request = Request::builder()
            .uri("http://example.com:81/foo/bar?query#fragment")
            .header(ACCEPT, "application/json")
            .body(empty())
            .unwrap();
        let buffer = encode_request(&mut request)?;
        assert_eq!(
            str::from_utf8(&buffer).unwrap(),
            "GET /foo/bar?query HTTP/1.1\r\nhost: example.com:81\r\naccept: application/json\r\n\r\n"
        );
        Ok(())
    }

    #[test]
    fn encode_post_request() -> Result<()> {
        let mut body = Cursor::new(b"skiptestbodybody");
        body.set_position(4);
        let mut request = Request::builder()
            .method(Method::POST)
            .uri("http://example.com/foo/bar?query#fragment")
            .header(ACCEPT, "application/json")
            .header(TRAILER, "x-test")
            .body(body)
            .unwrap();
        let buffer = encode_request(&mut request)?;
        assert_eq!(
            str::from_utf8(&buffer).unwrap(),
            "POST /foo/bar?query HTTP/1.1\r\nhost: example.com\r\naccept: application/json\r\ncontent-length: 12\r\n\r\ntestbodybody"
        );
        Ok(())
    }

    #[test]
    fn encode_post_request_without_body() -> Result<()> {
        let mut request = Request::builder()
            .method(Method::POST)
            .uri("http://example.com/foo/bar?query#fragment")
            .body(empty())
            .unwrap();
        let buffer = encode_request(&mut request)?;
        assert_eq!(
            str::from_utf8(&buffer).unwrap(),
            "POST /foo/bar?query HTTP/1.1\r\nhost: example.com\r\ncontent-length: 0\r\n\r\n"
        );
        Ok(())
    }

    #[test]
    fn client_announces_and_filters_chunked_trailers() -> Result<()> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let address = listener.local_addr()?;
        let timeout = Duration::from_secs(3);
        let peer = std::thread::spawn(move || -> Result<()> {
            let (mut stream, _) = listener.accept()?;
            stream.set_read_timeout(Some(timeout))?;
            let expected = format!(
                "POST / HTTP/1.1\r\nhost: {address}\r\naccept-encoding: identity\r\ntransfer-encoding: chunked\r\ntrailer: x-test\r\n\r\n000C\r\ntestbodybody\r\n0\r\nx-test: foo\r\n\r\n"
            );
            let mut wire = vec![0; expected.len()];
            stream.read_exact(&mut wire)?;
            assert_eq!(wire, expected.as_bytes());
            stream.write_all(b"HTTP/1.1 204 No Content\r\n\r\n")
        });
        let mut trailers = HeaderMap::new();
        trailers.insert("x-test", HeaderValue::from_static("foo"));
        trailers.insert("x-undeclared", HeaderValue::from_static("bar"));
        trailers.insert(CONTENT_TYPE, HeaderValue::from_static("text/plain"));
        let request = Request::post(format!("http://{address}/"))
            .header(TRAILER, "X-Test, Content-Type")
            .header(TRAILER, "x-test")
            .header(ACCEPT_ENCODING, "identity")
            .body(SimpleTrailers {
                read: b"testbodybody".as_slice(),
                trailers,
            })
            .unwrap();
        let response = Client::new()
            .with_global_timeout(timeout)
            .request(request)?;
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        peer.join().unwrap()
    }

    #[test]
    fn client_rejects_unsupported_requests_before_connecting() -> Result<()> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        listener.set_nonblocking(true)?;
        let uri = format!("http://{}/", listener.local_addr()?);
        let client = Client::new().with_global_timeout(Duration::from_secs(3));
        for (method, version, kind) in [
            (Method::POST, Version::HTTP_10, ErrorKind::InvalidInput),
            (Method::TRACE, Version::HTTP_11, ErrorKind::Unsupported),
            (Method::CONNECT, Version::HTTP_11, ErrorKind::Unsupported),
        ] {
            let request = Request::builder()
                .method(method)
                .uri(&uri)
                .version(version)
                .header(AUTHORIZATION, "test")
                .body(SimpleTrailers {
                    read: b"content",
                    trailers: HeaderMap::new(),
                })
                .unwrap();
            assert_eq!(client.request(request).unwrap_err().kind(), kind);
            assert_eq!(listener.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
        }
        Ok(())
    }

    struct SimpleTrailers {
        read: &'static [u8],
        trailers: HeaderMap,
    }

    impl Read for SimpleTrailers {
        fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
            self.read.read(buf)
        }
    }

    impl BodySource for SimpleTrailers {
        fn framing(&self) -> BodyFraming<'_> {
            BodyFraming::Chunked {
                trailers: self.read.is_empty().then_some(&self.trailers),
            }
        }
    }
}
