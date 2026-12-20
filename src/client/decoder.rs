use super::body::ReceivedResponseBody;
use super::pool::Lease;
use crate::io::decoder::{
    decode_headers, has_connection_token, read_header_bytes_into, validate_transfer_encoding,
    DEFAULT_SIZE,
};
use crate::model::{Method, Response, StatusCode, Version};
use crate::utils::{invalid_data_error, unsupported_error};
use httparse::ParserConfig;
use std::io::{BufRead, Result};
use std::mem::MaybeUninit;

pub(super) fn read_response_head(
    reader: &mut impl BufRead,
    buffer: &mut Vec<u8>,
) -> Result<http::response::Parts> {
    loop {
        read_header_bytes_into(&mut *reader, buffer)?;
        let mut headers = [MaybeUninit::uninit(); DEFAULT_SIZE];
        let mut parsed = httparse::Response::new(&mut []);
        if ParserConfig::default()
            .parse_response_with_uninit_headers(&mut parsed, buffer, &mut headers)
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
        let version = match parsed.version {
            Some(0) => Version::HTTP_10,
            Some(1) => Version::HTTP_11,
            _ => return Err(unsupported_error("Unsupported HTTP response version")),
        };
        let mut response = Response::new(());
        *response.status_mut() = status;
        *response.version_mut() = version;
        decode_headers(parsed.headers, response.headers_mut())?;
        validate_transfer_encoding(version, response.headers())?;
        if status == StatusCode::SWITCHING_PROTOCOLS {
            return Err(unsupported_error(
                "HTTP protocol upgrades are unsupported (101 Switching Protocols)",
            ));
        }
        buffer.clear();
        if !status.is_informational() {
            return Ok(response.into_parts().0);
        }
    }
}

pub(super) fn decode_response(
    mut parts: http::response::Parts,
    lease: Lease,
    method: &Method,
    keep_alive: bool,
) -> Result<Response<ReceivedResponseBody>> {
    let reusable = keep_alive
        && !has_connection_token(&parts.headers, "close")
        && (parts.version == Version::HTTP_11
            || has_connection_token(&parts.headers, "keep-alive"));
    let body = ReceivedResponseBody::new(&mut parts, lease, method, reusable)?;
    Ok(Response::from_parts(parts, body))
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
    #[cfg(feature = "flate2")]
    use flate2::{write::ZlibEncoder, Compression};
    use std::io::{BufRead, ErrorKind, Read, Write};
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

    fn decode_on_lease(
        mut lease: Lease,
        method: &Method,
        keep_alive: bool,
    ) -> Result<Response<ReceivedResponseBody>> {
        let parts = read_response_head(lease.reader_mut().unwrap(), &mut Vec::new())?;
        super::decode_response(parts, lease, method, keep_alive)
    }

    fn decode_response(bytes: &[u8]) -> Result<Response<ReceivedResponseBody>> {
        let pool = Pool::default();
        let (lease, peer, _) = response_connection(&pool, bytes)?;
        drop(peer);
        decode_on_lease(lease, &Method::GET, false)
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
            drop(decode_on_lease(lease, &Method::GET, true)?);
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
    fn rejects_transfer_encoding_on_http_10_responses_and_closes() -> Result<()> {
        for (method, wire) in [
            (
                Method::GET,
                b"HTTP/1.0 200 OK\r\nConnection: keep-alive\r\nTransfer-Encoding: chunked\r\n\r\n"
                    .as_slice(),
            ),
            (
                Method::HEAD,
                b"HTTP/1.0 200 OK\r\nContent-Length: 4\r\nTransfer-Encoding: chunked\r\n\r\n",
            ),
            (
                Method::GET,
                b"HTTP/1.0 103 Early Hints\r\nTransfer-Encoding: chunked\r\n\r\n",
            ),
        ] {
            let pool = Pool::default();
            let (lease, mut peer, _) = response_connection(&pool, wire)?;
            peer.set_read_timeout(Some(std::time::Duration::from_secs(3)))?;
            let error = decode_on_lease(lease, &method, true).unwrap_err();
            assert_eq!(error.kind(), ErrorKind::InvalidData);
            assert_eq!(peer.read(&mut [0])?, 0);
        }
        Ok(())
    }

    #[test]
    fn decode_response_without_payload() -> Result<()> {
        let response = decode_response(b"HTTP/1.1 404 Not Found\r\n\r\n".as_slice())?;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert_eq!(response.body().len(), None);
        Ok(())
    }

    #[test]
    fn reset_content_discards_the_body_and_reuses_only_complete_framing() -> Result<()> {
        for (fields_and_body, reuse) in [
            (
                "Content-Length: 4\r\nContent-Encoding: gzip\r\n\r\nbody",
                true,
            ),
            (
                "Transfer-Encoding: chunked\r\n\r\n4\r\nbody\r\n0\r\nX-Test: yes\r\n\r\n",
                true,
            ),
            ("Transfer-Encoding: chunked\r\n\r\n4\r\nbody\r\n", false),
        ] {
            let pool = Pool::default();
            let wire = format!("HTTP/1.1 205 Reset Content\r\n{fields_and_body}");
            let (mut lease, mut peer, origin) = response_connection(&pool, wire.as_bytes())?;
            assert_eq!(lease.reader_mut().unwrap().fill_buf()?, wire.as_bytes());
            let response = decode_on_lease(lease, &Method::GET, true)?;
            assert_eq!(response.status(), StatusCode::RESET_CONTENT);
            assert_eq!(response.body().len(), Some(0));
            assert!(response.body().trailers().is_none());
            assert!(response.into_body().to_vec()?.is_empty());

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
    fn decode_response_with_equal_content_lengths() -> Result<()> {
        let response = decode_response(b"HTTP/1.1 200 OK\r\nContent-Length: 4, 4\r\n\r\nbody")?;
        assert_eq!(response.headers()["content-length"], "4");
        assert_eq!(response.body().len(), Some(4));
        assert_eq!(response.into_body().to_string()?, "body");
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

        let encoded = encode_response(&mut response, Vec::new(), Version::HTTP_11, false, false)?;
        assert_eq!(encoded, b"HTTP/1.1 200 OK\r\ncontent-length: 3\r\n\r\nllo");
        Ok(())
    }

    #[cfg(feature = "server")]
    #[test]
    fn encode_received_body_with_trailers() -> Result<()> {
        let encoded = b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\ntest: foo\r\n\r\n";
        let mut response = decode_response(encoded)?;

        assert_eq!(
            encode_response(&mut response, Vec::new(), Version::HTTP_11, false, false)?,
            encoded
        );
        Ok(())
    }

    #[test]
    #[cfg(feature = "flate2")]
    fn decode_multimember_gzip_response() -> Result<()> {
        let mut wire =
            b"HTTP/1.1 200 OK\r\nContent-Encoding: GZIP\r\nContent-Length: 46\r\n\r\n".to_vec();
        wire.extend(GZIP_FOO);
        wire.extend(GZIP_FOO);
        assert_eq!(decode_response(&wire)?.into_body().to_string()?, "foofoo");
        Ok(())
    }

    #[test]
    #[cfg(feature = "flate2")]
    fn decode_deflate_response() -> Result<()> {
        let mut wire = b"HTTP/1.1 200 OK\r\nContent-Encoding: Deflate\r\n\r\n".to_vec();
        wire.extend(zlib(b"foo")?);
        assert_eq!(decode_response(&wire)?.into_body().to_string()?, "foo");
        Ok(())
    }

    #[test]
    #[cfg(feature = "flate2")]
    fn decode_stacked_codings_in_reverse_order() -> Result<()> {
        let encoded = zlib(GZIP_FOO)?;
        for headers in [
            "Content-Encoding: gzip, \tDeFlAtE\r\n",
            "Content-Encoding: gzip\r\nContent-Encoding: deflate\r\n",
        ] {
            let mut wire = format!("HTTP/1.1 200 OK\r\n{headers}\r\n").into_bytes();
            wire.extend(&encoded);
            assert_eq!(decode_response(&wire)?.into_body().to_string()?, "foo");
        }

        let mut wire = b"HTTP/1.1 200 OK\r\nContent-Encoding: other, deflate\r\n\r\n".to_vec();
        wire.extend(&encoded);
        assert_eq!(decode_response(&wire)?.into_body().to_vec()?, encoded);
        Ok(())
    }

    #[test]
    #[cfg(feature = "flate2")]
    fn compressed_bodies_check_the_http_message_boundary() -> Result<()> {
        let deflate = zlib(b"foo")?;
        for (coding, encoded) in [("gzip", GZIP_FOO), ("deflate", deflate.as_slice())] {
            let mut wire = format!(
                "HTTP/1.1 200 OK\r\nContent-Encoding: {coding}\r\nTransfer-Encoding: chunked\r\n\r\n{:X}\r\n",
                encoded.len()
            )
            .into_bytes();
            wire.extend(encoded);
            wire.extend(b"\r\n");
            let mut complete = wire.clone();
            complete.extend(b"0\r\nX-Test: yes\r\n\r\n");
            let mut body = decode_response(&complete)?.into_body();
            let mut decoded = String::new();
            body.read_to_string(&mut decoded)?;
            assert_eq!(decoded, "foo");
            assert_eq!(body.trailers().unwrap()["x-test"], "yes");
            assert_eq!(body.read(&mut [0])?, 0);

            assert!(decode_response(&wire)?.into_body().to_vec().is_err());
            wire = format!(
                "HTTP/1.1 200 OK\r\nContent-Encoding: {coding}\r\nContent-Length: {}\r\n\r\n",
                encoded.len() + 1
            )
            .into_bytes();
            wire.extend(encoded);
            assert!(decode_response(&wire)?.into_body().to_vec().is_err());
        }
        Ok(())
    }

    #[cfg(feature = "flate2")]
    const GZIP_FOO: &[u8] =
        b"\x1f\x8b\x08\x00\xac\x94\xdfd\x02\xffK\xcb\xcf\x07\x00!es\x8c\x03\x00\x00\x00";

    #[cfg(feature = "flate2")]
    fn zlib(data: &[u8]) -> Result<Vec<u8>> {
        let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(data)?;
        encoder.finish()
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
