use super::body::ReceivedRequestBody;
use crate::io::decoder::{
    decode_headers, read_header_bytes_into, validate_transfer_encoding, DEFAULT_SIZE,
};
use crate::model::header::HOST;
use crate::model::uri::{Authority, Scheme};
use crate::model::{HeaderValue, Method, Request, Uri, Version};
use crate::utils::{invalid_data_error, unsupported_error};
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
    let host = decode_host(&request)?;
    match (&uri_parts.scheme, &uri_parts.authority) {
        (Some(scheme), _) if *scheme != Scheme::HTTP => {
            return Err(invalid_data_error("The HTTP URL scheme must be 'http'"));
        }
        (Some(_), Some(authority)) => {
            if !valid_host_authority(authority) {
                return Err(invalid_data_error("Invalid request target authority"));
            }
            if host.is_some() {
                request.headers_mut().insert(
                    HOST,
                    HeaderValue::from_str(authority.as_str()).map_err(invalid_data_error)?,
                );
            }
        }
        _ => {
            uri_parts.authority = uri_parts.authority.or(host);
            uri_parts.scheme = uri_parts.authority.as_ref().map(|_| Scheme::HTTP);
        }
    }
    *request.uri_mut() = Uri::from_parts(uri_parts).map_err(invalid_data_error)?;
    Ok(request)
}

fn decode_host(request: &Request<()>) -> Result<Option<Authority>> {
    let mut hosts = request.headers().get_all(HOST).into_iter();
    let Some(value) = hosts.next() else {
        return if request.version() == Version::HTTP_11 {
            Err(invalid_data_error("No host header in HTTP request"))
        } else {
            Ok(None)
        };
    };
    if hosts.next().is_some() {
        return Err(invalid_data_error("Host must be set only once"));
    }
    let authority = Authority::try_from(value.as_bytes())
        .map_err(|e| invalid_data_error(format!("Invalid host header value: {e}")))?;
    if !valid_host_authority(&authority) {
        return Err(invalid_data_error("Invalid host header value"));
    }
    Ok(Some(authority))
}

fn valid_host_authority(authority: &Authority) -> bool {
    let host = authority.host();
    // The full authority must be just the host and an optional port.
    !host.is_empty()
        && valid_host_name(host)
        && authority.as_str().strip_prefix(host).is_some_and(|suffix| {
            suffix.is_empty()
                || suffix
                    .strip_prefix(':')
                    .is_some_and(|port| port.bytes().all(|byte| byte.is_ascii_digit()))
        })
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
    fn decode_request_target_absolute_form_uses_target_authority() -> Result<()> {
        let target = "http://www.example.org:8080/where?q=now";
        for (version, host, expected_host) in [
            ("HTTP/1.0", "", None),
            (
                "HTTP/1.1",
                "Host: example.com\r\n",
                Some("www.example.org:8080"),
            ),
        ] {
            let wire = format!("GET {target} {version}\r\n{host}\r\n");
            let request = decode_request_headers(&mut wire.as_bytes())?;
            assert_eq!(request.uri(), target);
            let host = request.headers().get(HOST).map(HeaderValue::as_bytes);
            assert_eq!(host, expected_host.map(str::as_bytes));
        }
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
    fn rejects_invalid_absolute_request_targets() {
        for target in ["https://example.com/", "http://user@example.com/"] {
            let wire = format!("GET {target} HTTP/1.1\r\nHost: example.com\r\n\r\n");
            let error = decode_request_headers(&mut wire.as_bytes()).unwrap_err();
            assert_eq!(error.kind(), ErrorKind::InvalidData, "{target}");
        }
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
