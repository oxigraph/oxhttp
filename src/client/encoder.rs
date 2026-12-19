use crate::io::encoder::{encode_body, encode_header, encode_headers, serialize_version};
use crate::io::BUFFER_CAPACITY;
use crate::model::header::HOST;
use crate::model::{BodySource, HeaderValue, Method, Request};
use crate::utils::invalid_input_error;
use std::io::{BufWriter, Result, Write};

pub(super) fn send_request<W: Write>(
    request: &mut Request<impl BodySource>,
    stream: W,
) -> Result<W> {
    encode_request(request, BufWriter::with_capacity(BUFFER_CAPACITY, stream))?
        .into_inner()
        .map_err(|error| error.into_error())
}

fn encode_request<W: Write>(request: &mut Request<impl BodySource>, mut writer: W) -> Result<W> {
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
            &mut writer,
            "{} {}?{query} {version_str}\r\n",
            request.method(),
            request.uri().path()
        )?;
    } else {
        write!(
            &mut writer,
            "{} {} {version_str}\r\n",
            request.method(),
            request.uri().path(),
        )?;
    }

    encode_header(&HOST, &host, &mut writer)?;
    encode_headers(request.headers(), &mut writer)?;

    // body with content-length if existing
    let must_include_body = does_request_must_include_body(request.method());
    encode_body(request.body_mut(), &mut writer, must_include_body)?;

    Ok(writer)
}

fn does_request_must_include_body(method: &Method) -> bool {
    matches!(
        *method,
        Method::POST | Method::PUT | Method::PATCH | Method::QUERY
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::Client;
    use crate::model::header::{
        ACCEPT, AUTHORIZATION, CONTENT_LANGUAGE, COOKIE, PROXY_AUTHORIZATION,
    };
    use crate::model::{BodyFraming, HeaderMap, HeaderValue, Version};
    use std::io::{empty, Cursor, ErrorKind, Read};
    use std::net::{Ipv4Addr, TcpListener};
    use std::str;
    use std::time::Duration;

    #[test]
    fn encode_get_request() -> Result<()> {
        let mut request = Request::builder()
            .uri("http://example.com:81/foo/bar?query#fragment")
            .header(ACCEPT, "application/json")
            .body(empty())
            .unwrap();
        let buffer = encode_request(&mut request, Vec::new())?;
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
            .body(body)
            .unwrap();
        let buffer = encode_request(&mut request, Vec::new())?;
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
        let buffer = encode_request(&mut request, Vec::new())?;
        assert_eq!(
            str::from_utf8(&buffer).unwrap(),
            "POST /foo/bar?query HTTP/1.1\r\nhost: example.com\r\ncontent-length: 0\r\n\r\n"
        );
        Ok(())
    }

    #[test]
    fn encode_post_request_with_chunked() -> Result<()> {
        let mut trailers = HeaderMap::new();
        trailers.append(CONTENT_LANGUAGE, HeaderValue::from_static("foo"));
        for name in [AUTHORIZATION, COOKIE, PROXY_AUTHORIZATION] {
            trailers.insert(name, HeaderValue::from_static("test"));
        }

        let mut request = Request::builder()
            .method(Method::POST)
            .uri("http://example.com/foo/bar?query#fragment")
            .body(SimpleTrailers {
                read: b"testbodybody".as_slice(),
                trailers,
            })
            .unwrap();
        let buffer = encode_request(&mut request, Vec::new())?;
        assert_eq!(
            str::from_utf8(&buffer).unwrap(),
            "POST /foo/bar?query HTTP/1.1\r\nhost: example.com\r\ntransfer-encoding: chunked\r\n\r\nC\r\ntestbodybody\r\n0\r\ncontent-language: foo\r\n\r\n"
        );
        Ok(())
    }

    #[test]
    fn client_rejects_unsupported_requests_before_connecting() -> Result<()> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        listener.set_nonblocking(true)?;
        let uri = format!("http://{}/", listener.local_addr()?);
        let client = Client::new().with_global_timeout(Duration::from_secs(3));
        for (method, version) in [
            (Method::POST, Version::HTTP_10),
            (Method::TRACE, Version::HTTP_11),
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
            assert_eq!(
                client.request(request).unwrap_err().kind(),
                ErrorKind::InvalidInput
            );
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
