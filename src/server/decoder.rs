use super::body::ReceivedRequestBody;
use crate::io::decoder::{
    decode_headers, read_header_bytes_into, validate_transfer_encoding, DEFAULT_SIZE,
};
use crate::model::header::HOST;
use crate::model::uri::{Authority, Scheme};
use crate::model::{HeaderValue, Method, Request, Uri, Version};
use crate::utils::{invalid_data_error, unsupported_error};
use http::{HeaderMap, HeaderName};
use httparse::ParserConfig;
use std::io::{BufRead, BufReader, Result};
use std::mem::MaybeUninit;
use std::net::{Ipv6Addr, TcpStream};
use std::str::FromStr;
use std::sync::Arc;

pub(super) fn decode_request_headers(reader: &mut impl BufRead) -> Result<Request<()>> {
    // Let's read the headers
    let mut buffer = Vec::with_capacity(DEFAULT_SIZE);
    read_header_bytes_into(reader, &mut buffer)?;
    let mut headers = [MaybeUninit::uninit(); DEFAULT_SIZE];
    let mut parsed_request = httparse::Request::new(&mut []);
    if ParserConfig::default()
        .parse_request_with_uninit_headers(&mut parsed_request, &buffer, &mut headers)
        .map_err(invalid_data_error)?
        .is_partial()
    {
        return Err(invalid_data_error(
            "Partial HTTP headers containing two line jumps",
        ));
    }

    let mut request = Request::new(());
    decode_headers(parsed_request.headers, request.headers_mut())?;
    if let Some(version) = parsed_request.version {
        *request.version_mut() = match version {
            0 => Version::HTTP_10,
            1 => Version::HTTP_11,
            _ => {
                return Err(unsupported_error(format!(
                    "Unsupported HTTP version {version}"
                )))
            }
        };
    }
    validate_transfer_encoding(request.version(), request.headers())?;

    *request.method_mut() = Method::from_str(
        parsed_request
            .method
            .ok_or_else(|| invalid_data_error("No method in the HTTP request"))?,
    )
    .map_err(invalid_data_error)?;

    // URI
    let path = parsed_request
        .path
        .ok_or_else(|| invalid_data_error("No path in the HTTP request"))?;
    let mut uri_parts = Uri::try_from(path)
        .map_err(invalid_data_error)?
        .into_parts();
    if *uri_parts.scheme.get_or_insert(Scheme::HTTP) != Scheme::HTTP {
        return Err(invalid_data_error("The HTTP URL scheme must be 'http'"));
    }
    if let Some(host) = unique_header(request.headers(), &HOST)? {
        uri_parts.authority.get_or_insert(parse_host(host)?);
    } else if request.version() == Version::HTTP_11 || uri_parts.authority.is_none() {
        return Err(invalid_data_error("No host header in HTTP request"));
    }
    *request.uri_mut() = Uri::from_parts(uri_parts).map_err(invalid_data_error)?;
    Ok(request)
}

fn parse_host(value: &HeaderValue) -> Result<Authority> {
    let authority = Authority::try_from(value.as_bytes())
        .map_err(|e| invalid_data_error(format!("Invalid host header value: {e}")))?;
    let host = authority.host();
    // The full authority must be just the host and an optional port.
    let valid_port = if let Some(suffix) = authority.as_str().strip_prefix(host) {
        suffix.is_empty()
            || suffix
                .strip_prefix(':')
                .is_some_and(|port| port.bytes().all(|byte| byte.is_ascii_digit()))
    } else {
        false
    };
    if host.is_empty() || !valid_port || !valid_host_name(host) {
        return Err(invalid_data_error("Invalid host header value"));
    }
    Ok(authority)
}

fn valid_host_name(host: &str) -> bool {
    let Some(literal) = host
        .strip_prefix('[')
        .and_then(|host| host.strip_suffix(']'))
    else {
        return !host.contains(['[', ']']);
    };
    let Some(future) = literal.strip_prefix(['v', 'V']) else {
        return literal.parse::<Ipv6Addr>().is_ok();
    };
    // Authority already checks the URI character set, but allows percent escapes in brackets.
    future.split_once('.').is_some_and(|(version, address)| {
        !version.is_empty()
            && version.bytes().all(|byte| byte.is_ascii_hexdigit())
            && !address.is_empty()
            && !address.contains('%')
    })
}

pub(super) fn decode_request_body(
    request: Request<()>,
    reader: BufReader<TcpStream>,
    writer: Arc<TcpStream>,
) -> Result<Request<ReceivedRequestBody>> {
    let (mut parts, ()) = request.into_parts();
    let body = ReceivedRequestBody::new(&mut parts.headers, reader, writer)?;
    Ok(Request::from_parts(parts, body))
}

fn unique_header<'a>(headers: &'a HeaderMap, name: &HeaderName) -> Result<Option<&'a HeaderValue>> {
    let mut headers = headers.get_all(name).iter();
    let value = headers.next();
    if headers.next().is_some() {
        return Err(invalid_data_error(format!("{name} must be set only once")));
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::io::BUFFER_CAPACITY;
    use crate::model::HeaderName;
    use std::io::{ErrorKind, Write};
    use std::net::{Ipv4Addr, TcpListener};

    fn decode_request_body(
        request: Request<()>,
        bytes: &[u8],
    ) -> Result<Request<ReceivedRequestBody>> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let mut writer = TcpStream::connect(listener.local_addr()?)?;
        let (reader, _) = listener.accept()?;
        writer.write_all(bytes)?;
        drop(writer);
        let writer = Arc::new(reader.try_clone()?);
        super::decode_request_body(
            request,
            BufReader::with_capacity(BUFFER_CAPACITY, reader),
            writer,
        )
    }

    #[test]
    fn decode_request_target_origin_form() -> Result<()> {
        for host in ["[2001:db8::1]:8080", "[v1.example]"] {
            let wire = format!("GET /where?q=now HTTP/1.1\r\nHost: {host}\r\n\r\n");
            let request = decode_request_headers(&mut wire.as_bytes())?;
            assert_eq!(
                request.uri().to_string(),
                format!("http://{host}/where?q=now")
            );
        }
        Ok(())
    }

    #[test]
    fn decode_request_target_absolute_form_with_host() -> Result<()> {
        let request = decode_request_headers(
            &mut b"GET http://www.example.org/pub/WWW/TheProject.html HTTP/1.1\nHost: example.com\n\n"
                .as_slice(),
        )?;
        assert_eq!(
            request.uri().to_string(),
            "http://www.example.org/pub/WWW/TheProject.html"
        );
        Ok(())
    }

    #[test]
    fn decode_request_target_absolute_form_rejects_missing_or_invalid_host() {
        for headers in [
            "",
            "Host: example.com\r\nHost: example.com\r\n",
            "Host: example.com@example.com\r\n",
            "Host: example.com:abc\r\n",
            "Host: [invalid]\r\n",
        ] {
            let wire = format!("GET http://www.example.org/ HTTP/1.1\r\n{headers}\r\n");
            let error = decode_request_headers(&mut wire.as_bytes()).unwrap_err();
            assert_eq!(error.kind(), ErrorKind::InvalidData, "{headers:?}");
        }
    }

    #[test]
    fn decode_request_target_absolute_form_wrong_scheme() {
        assert!(decode_request_headers(
            &mut b"GET https://www.example.org/pub/WWW/TheProject.html HTTP/1.1\nHost: www.example.org\n\n"
                .as_slice(),
        )
        .is_err());
    }

    #[test]
    fn decode_invalid_request_target_relative_form_with_host() {
        assert!(decode_request_headers(
            &mut b"GET /foo<bar HTTP/1.1\nhost: www.example.com\n\n".as_slice(),
        )
        .is_err());
    }

    #[test]
    fn decode_request_target_asterisk_form() -> Result<()> {
        let request = decode_request_headers(
            &mut b"OPTIONS * HTTP/1.1\nHost: www.example.org:8001\n\n".as_slice(),
        )?;
        assert_eq!(request.uri().path(), "*");
        Ok(())
    }

    #[test]
    fn decode_request_with_header() -> Result<()> {
        let request = decode_request_headers(
            &mut b"GET / HTTP/1.1\nHost: www.example.org:8001\nFoo: v1\nbar: vbar\nfoo: v2\n\n"
                .as_slice(),
        )?;
        assert_eq!(request.uri().to_string(), "http://www.example.org:8001/");
        assert_eq!(
            request
                .headers()
                .get_all(HeaderName::from_str("foo").unwrap())
                .into_iter()
                .collect::<Vec<_>>(),
            vec!["v1", "v2"]
        );
        assert_eq!(
            request
                .headers()
                .get(HeaderName::from_str("Bar").unwrap())
                .unwrap(),
            "vbar"
        );
        Ok(())
    }

    #[test]
    fn decode_request_with_body() -> Result<()> {
        let mut read =
            b"GET / HTTP/1.1\nHost: www.example.org:8001\ncontent-length: 9\n\nfoobarbar"
                .as_slice();
        let request = decode_request_body(decode_request_headers(&mut read)?, read)?;
        assert_eq!(request.into_body().to_string()?, "foobarbar");
        Ok(())
    }

    #[test]
    fn decode_request_empty_header_name() {
        assert!(decode_request_headers(
            &mut b"GET / HTTP/1.1\nHost: www.example.org:8001\n: foo".as_slice()
        )
        .is_err());
    }

    #[test]
    fn decode_request_invalid_header_name_char() {
        assert!(decode_request_headers(
            &mut b"GET / HTTP/1.1\nHost: www.example.org:8001\nCont\xE9: foo".as_slice()
        )
        .is_err());
    }

    #[test]
    fn decode_request_invalid_header_value_char() {
        assert!(decode_request_headers(
            &mut b"GET / HTTP/1.1\nHost: www.example.org:8001\nCont\t: foo\rbar\r\nTest: test"
                .as_slice()
        )
        .is_err());
    }

    #[test]
    fn decode_request_empty() {
        assert_eq!(
            decode_request_headers(&mut b"".as_slice())
                .err()
                .map(|e| e.kind()),
            Some(ErrorKind::ConnectionAborted)
        );
    }

    #[test]
    fn decode_request_stop_in_header() {
        assert_eq!(
            decode_request_headers(&mut b"GET /\r\n".as_slice())
                .err()
                .map(|e| e.kind()),
            Some(ErrorKind::ConnectionAborted)
        );
    }

    #[test]
    fn decode_request_stop_in_body() -> Result<()> {
        let mut read =
            b"POST / HTTP/1.1\r\nhost: example.com\r\ncontent-length: 12\r\n\r\nfoobar".as_slice();
        assert_eq!(
            decode_request_body(decode_request_headers(&mut read)?, read)?
                .into_body()
                .to_vec()
                .err()
                .map(|e| e.kind()),
            Some(ErrorKind::ConnectionAborted)
        );
        Ok(())
    }

    #[test]
    fn decode_request_http_1_0() -> Result<()> {
        let mut read =
            b"POST http://example.com/foo HTTP/1.0\r\ncontent-length: 12\r\n\r\nfoobar".as_slice();
        let request = decode_request_body(decode_request_headers(&mut read)?, read)?;
        assert_eq!(request.version(), Version::HTTP_10);
        assert_eq!(request.uri().to_string(), "http://example.com/foo");
        Ok(())
    }

    #[test]
    fn decode_request_with_equal_content_lengths() -> Result<()> {
        let mut wire = b"POST / HTTP/1.1\r\nHost: localhost\r\nContent-Length: 4\r\nContent-Length: 4\r\n\r\nbody".as_slice();
        let request = decode_request_headers(&mut wire)?;
        let request = decode_request_body(request, wire)?;
        assert_eq!(
            request.headers().get_all("content-length").iter().count(),
            1
        );
        assert_eq!(request.into_body().to_string()?, "body");
        Ok(())
    }
}
