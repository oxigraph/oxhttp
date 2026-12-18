use super::body::ReceivedResponseBody;
use super::pool::Lease;
use crate::io::decoder::{decode_headers, read_header_bytes, DEFAULT_SIZE};
use crate::model::header::CONNECTION;
use crate::model::{HeaderMap, Method, Response, StatusCode, Version};
use crate::utils::invalid_data_error;
use httparse::ParserConfig;
use std::io::{Error, ErrorKind, Result};
use std::mem::MaybeUninit;

pub(super) fn decode_response(
    mut lease: Lease,
    method: &Method,
    keep_alive: bool,
) -> Result<Response<ReceivedResponseBody>> {
    let parts = loop {
        let buffer = read_header_bytes(lease.reader_mut().unwrap())?;
        let mut headers = [MaybeUninit::uninit(); DEFAULT_SIZE];
        let mut parsed = httparse::Response::new(&mut []);
        if ParserConfig::default()
            .parse_response_with_uninit_headers(&mut parsed, &buffer, &mut headers)
            .map_err(invalid_data_error)?
            .is_partial()
        {
            return Err(invalid_data_error("Incomplete HTTP response headers"));
        }
        let status = StatusCode::from_u16(
            parsed
                .code
                .ok_or_else(|| invalid_data_error("Missing HTTP response status"))?,
        )
        .map_err(invalid_data_error)?;
        if status == StatusCode::SWITCHING_PROTOCOLS {
            return Err(Error::new(
                ErrorKind::Unsupported,
                "HTTP protocol upgrades are unsupported (101 Switching Protocols)",
            ));
        }
        let version = match parsed.version {
            Some(0) => Version::HTTP_10,
            Some(1) => Version::HTTP_11,
            _ => return Err(invalid_data_error("Unsupported HTTP response version")),
        };
        let mut response = Response::new(());
        *response.status_mut() = status;
        *response.version_mut() = version;
        decode_headers(parsed.headers, response.headers_mut())?;
        if !status.is_informational() {
            break response.into_parts().0;
        }
    };
    let tunnel = *method == Method::CONNECT && parts.status.is_success();
    let bodyless = tunnel
        || *method == Method::HEAD
        || matches!(
            parts.status,
            StatusCode::NO_CONTENT | StatusCode::NOT_MODIFIED
        );
    let reusable = keep_alive
        && !tunnel
        && !has_connection_token(&parts.headers, "close")
        && (parts.version == Version::HTTP_11
            || has_connection_token(&parts.headers, "keep-alive"));
    let body = ReceivedResponseBody::new(&parts.headers, lease, bodyless, reusable)?;
    Ok(Response::from_parts(parts, body))
}

pub(super) fn has_connection_token(headers: &HeaderMap, token: &str) -> bool {
    headers.get_all(CONNECTION).iter().any(|value| {
        value.as_bytes().split(|byte| *byte == b',').any(|value| {
            let start = value.iter().position(|byte| !matches!(byte, b' ' | b'\t'));
            let end = value.iter().rposition(|byte| !matches!(byte, b' ' | b'\t'));
            matches!((start, end), (Some(start), Some(end)) if value[start..=end].eq_ignore_ascii_case(token.as_bytes()))
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::pool::{Origin, Pool};
    use crate::client::stream::ConnectionReader;
    use crate::model::header::{CONTENT_ENCODING, CONTENT_TYPE};
    use crate::model::HeaderName;
    #[cfg(feature = "server")]
    use crate::server::encoder::encode_response;
    use std::io::{BufRead, Read, Write};
    use std::net::{Ipv4Addr, TcpListener, TcpStream};

    fn response_connection(
        pool: &Pool,
        bytes: &[u8],
    ) -> Result<(Lease, TcpStream, Origin<'static>)> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let address = listener.local_addr()?;
        let reader = TcpStream::connect(address)?;
        let (mut peer, _) = listener.accept()?;
        peer.write_all(bytes)?;
        let origin = Origin {
            secure: false,
            host: "localhost".into(),
            port: address.port(),
        };
        let mut lease = pool.acquire(&origin, None)?;
        lease.prepare(None, || Ok(ConnectionReader::from_tcp(reader)))?;
        Ok((lease, peer, origin))
    }

    fn decode_response(bytes: &[u8]) -> Result<Response<ReceivedResponseBody>> {
        let pool = Pool::default();
        let (lease, peer, _) = response_connection(&pool, bytes)?;
        drop(peer);
        super::decode_response(lease, &Method::GET, false)
    }

    #[test]
    fn dropping_a_body_reuses_only_buffered_responses() -> Result<()> {
        for (wire, reuse) in [
            (
                b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\none".as_slice(),
                true,
            ),
            (
                b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\none\r\n0\r\n\r\n",
                true,
            ),
            (b"HTTP/1.1 200 OK\r\nContent-Length: 99\r\n\r\n", false),
        ] {
            let pool = Pool::default();
            let (mut lease, mut peer, origin) = response_connection(&pool, wire)?;
            assert_eq!(lease.reader_mut().unwrap().fill_buf()?, wire);
            drop(super::decode_response(lease, &Method::GET, true)?);
            if reuse {
                assert!(pool
                    .acquire(&origin, None)?
                    .prepare(None, || unreachable!())?);
            } else {
                peer.set_read_timeout(Some(std::time::Duration::from_secs(3)))?;
                assert_eq!(peer.read(&mut [0])?, 0);
            }
        }
        Ok(())
    }

    #[test]
    fn rejects_switching_protocols() {
        let error = decode_response(
            b"HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\r\n",
        )
        .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Unsupported);
    }

    #[test]
    fn decode_response_without_payload() -> Result<()> {
        let response = decode_response(b"HTTP/1.1 404 Not Found\r\n\r\n".as_slice())?;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert_eq!(response.body().len(), None);
        Ok(())
    }

    #[test]
    fn decode_response_with_fixed_payload() -> Result<()> {
        let response = decode_response(
            b"HTTP/1.1 200 OK\r\ncontent-type: text/plain\r\ncontent-length:12\r\n\r\ntestbodybody"
                .as_slice(),
        )?;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers().get(CONTENT_TYPE).unwrap(), "text/plain");
        assert_eq!(response.into_body().to_string()?, "testbodybody");
        Ok(())
    }

    #[test]
    fn decode_response_with_trailer() -> Result<()> {
        let response = decode_response(
            b"HTTP/1.1 200 OK\r\ncontent-type: text/plain\r\ntransfer-encoding:chunked\r\n\r\n4\r\nWiki\r\n5\r\npedia\r\nE\r\n in\r\n\r\nchunks.\r\n0\r\ntest: foo\r\n\r\n".as_slice()
        )?;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers().get(CONTENT_TYPE).unwrap(), "text/plain");
        let mut buf = String::new();
        let mut body = response.into_body();
        body.read_to_string(&mut buf)?;
        assert_eq!(buf, "Wikipedia in\r\n\r\nchunks.");
        assert_eq!(
            body.trailers()
                .unwrap()
                .get(HeaderName::from_static("test"))
                .unwrap(),
            "foo"
        );
        assert_eq!(body.read(&mut [0])?, 0);
        Ok(())
    }

    #[cfg(feature = "server")]
    #[test]
    fn encode_received_body_after_partial_read() -> Result<()> {
        let mut response = decode_response(b"HTTP/1.1 200 OK\r\ncontent-length: 5\r\n\r\nhello")?;
        response.body_mut().read_exact(&mut [0; 2])?;

        let encoded = encode_response(&mut response, Vec::new(), false)?;
        assert_eq!(encoded, b"HTTP/1.1 200 OK\r\ncontent-length: 3\r\n\r\nllo");
        Ok(())
    }

    #[cfg(feature = "server")]
    #[test]
    fn encode_received_body_with_trailers() -> Result<()> {
        let encoded = b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\ntest: foo\r\n\r\n";
        let mut response = decode_response(encoded)?;

        assert_eq!(encode_response(&mut response, Vec::new(), false)?, encoded);
        Ok(())
    }

    #[test]
    #[cfg(feature = "flate2")]
    fn decode_gzip_response() -> Result<()> {
        let response = decode_response(b"HTTP/1.1 200 OK\r\ncontent-type: text/plain\r\ncontent-encoding: gzip\r\ncontent-length: 23\r\n\r\n\x1f\x8b\x08\x00\xac\x94\xdfd\x02\xffK\xcb\xcf\x07\x00!es\x8c\x03\x00\x00\x00".as_slice())?;
        assert_eq!(response.into_body().to_string()?, "foo");
        Ok(())
    }

    #[test]
    #[cfg(feature = "flate2")]
    fn decode_deflate_response() -> Result<()> {
        let response = decode_response(b"HTTP/1.1 200 OK\r\ncontent-type: text/plain\r\ncontent-encoding: deflate\r\ncontent-length: 5\r\n\r\nK\xcb\xcf\x07\x00".as_slice())?;
        assert_eq!(response.into_body().to_string()?, "foo");
        Ok(())
    }

    #[test]
    fn decode_unknown_response() -> Result<()> {
        let response = decode_response(b"HTTP/1.1 200 OK\r\ncontent-type: text/plain\r\ncontent-encoding: foo\r\ncontent-length: 5\r\n\r\nfoooo".as_slice())?;
        assert_eq!(response.headers().get(CONTENT_ENCODING).unwrap(), "foo");
        assert_eq!(response.into_body().to_string()?, "foooo");
        Ok(())
    }

    #[test]
    fn rejects_malformed_chunked_bodies() -> Result<()> {
        for wire in [
            b"HTTP/1.1 200 OK\r\ntransfer-encoding:chunked\r\n\r\nh\r\nWiki\r\n0\r\n\r\n".as_slice(),
            b"HTTP/1.1 200 OK\r\ntransfer-encoding:chunked\r\n\r\n4\r\nWiki\r\n0\r\ntest\n: foo\r\n\r\n",
            b"HTTP/1.1 200 OK\r\ntransfer-encoding:chunked\r\n\r\nf\r\nWiki",
        ] {
            assert!(decode_response(wire)?.into_body().to_vec().is_err(), "{wire:?}");
        }
        Ok(())
    }

    #[test]
    fn rejects_malformed_response_headers() {
        for wire in [
            b"".as_slice(),
            b"HTTP/1.1 404 Not Found\r\n",
            b"HTTP/1.1 200 OK\r\n: foo\r\n\r\n",
            b"HTTP/1.1 200 OK\r\nCont\xE9: foo\r\n\r\n",
            b"HTTP/1.1 200 OK\r\nCont\t: foo\rbar\r\nTest: test\r\n\r\n",
        ] {
            assert!(decode_response(wire).is_err(), "{wire:?}");
        }
    }

    #[test]
    fn decode_response_stop_in_body() -> Result<()> {
        assert!(decode_response(
            b"HTTP/1.1 200 OK\r\ncontent-length: 12\r\n\r\nfoobar".as_slice()
        )?
        .into_body()
        .to_vec()
        .is_err());
        Ok(())
    }

    #[test]
    fn decode_response_content_length_and_transfer_encoding() {
        assert!(decode_response(
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nContent-Length: 222\r\n\r\n",
        )
        .is_err());
    }
}
