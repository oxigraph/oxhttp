use crate::io::decoder::comma_separated_header_values;
use crate::io::BUFFER_CAPACITY;
use crate::model::header::{
    ACCEPT_RANGES, AUTHORIZATION, CACHE_CONTROL, CONNECTION, CONTENT_DISPOSITION, CONTENT_ENCODING,
    CONTENT_LANGUAGE, CONTENT_LENGTH, CONTENT_LOCATION, CONTENT_RANGE, CONTENT_TYPE, COOKIE, DATE,
    ETAG, EXPECT, EXPIRES, HOST, IF_MATCH, IF_MODIFIED_SINCE, IF_NONE_MATCH, IF_RANGE,
    IF_UNMODIFIED_SINCE, LOCATION, MAX_FORWARDS, PROXY_AUTHENTICATE, PROXY_AUTHORIZATION, RANGE,
    RETRY_AFTER, SET_COOKIE, STRICT_TRANSPORT_SECURITY, TE, TRAILER, TRANSFER_ENCODING, UPGRADE,
    VARY, WWW_AUTHENTICATE,
};
use crate::model::{BodyFraming, BodySource, HeaderMap, HeaderName, HeaderValue, Version};
use crate::utils::invalid_input_error;
use std::io::{copy, Error, ErrorKind, Read, Result, Write};

pub(crate) fn encode_headers<'a>(
    headers: impl IntoIterator<Item = (&'a HeaderName, &'a HeaderValue)>,
    writer: &mut impl Write,
) -> Result<()> {
    for (name, value) in headers {
        encode_header(name, value, writer)?;
    }
    Ok(())
}

pub(crate) fn encode_header(
    name: &HeaderName,
    value: &HeaderValue,
    writer: &mut impl Write,
) -> Result<()> {
    write!(writer, "{name}: ")?;
    writer.write_all(value.as_bytes())?;
    writer.write_all(b"\r\n")
}

pub(crate) enum BodyEncoding {
    Fixed(u64),
    Chunked(Vec<HeaderName>),
}

pub(crate) fn encode_body_head(
    body: &impl BodySource,
    headers: &HeaderMap,
    writer: &mut impl Write,
    must_include_body: bool,
) -> Result<BodyEncoding> {
    let framing = match body.framing() {
        BodyFraming::Fixed(length) => {
            if must_include_body || length > 0 {
                encode_header(&CONTENT_LENGTH, &HeaderValue::from(length), writer)?;
            }
            BodyEncoding::Fixed(length)
        }
        BodyFraming::Chunked { trailers } => {
            encode_header(
                &TRANSFER_ENCODING,
                &HeaderValue::from_static("chunked"),
                writer,
            )?;
            let mut declared = Vec::new();
            let names = comma_separated_header_values(headers, &TRAILER)
                .filter_map(|name| HeaderName::from_bytes(name).ok())
                .chain(trailers.into_iter().flat_map(HeaderMap::keys).cloned());
            for name in names {
                if !forbidden_trailer(&name) && !declared.contains(&name) {
                    declared.push(name);
                }
            }
            if !declared.is_empty() {
                encode_header(
                    &TRAILER,
                    &HeaderValue::from_str(&declared.join(", "))
                        .expect("composed of valid trailer names"),
                    writer,
                )?;
            }
            BodyEncoding::Chunked(declared)
        }
    };
    writer.write_all(b"\r\n")?;
    Ok(framing)
}

pub(crate) fn encode_body_content(
    body: &mut impl BodySource,
    writer: &mut impl Write,
    framing: BodyEncoding,
) -> Result<()> {
    let declared = match framing {
        BodyEncoding::Chunked(declared) => declared,
        BodyEncoding::Fixed(length) => {
            if length > 0 {
                let copied = copy(&mut body.take(length), writer)?;
                if copied != length {
                    return Err(Error::new(
                        ErrorKind::UnexpectedEof,
                        format!("Expected {length} body bytes, read {copied}"),
                    ));
                }
            }
            return Ok(());
        }
    };

    // Fit each framed chunk in the server's buffer and its size in four hex digits.
    const CHUNK_HEADER_LEN: usize = b"0000\r\n".len();
    const _: () = assert!(BUFFER_CAPACITY <= u16::MAX as usize);
    let mut buffer = vec![0; BUFFER_CAPACITY];
    loop {
        // The next read may wait for the peer to receive the headers or a chunk.
        writer.flush()?;
        let read = body.read(&mut buffer[CHUNK_HEADER_LEN..BUFFER_CAPACITY - 2])?;
        if read == 0 {
            break;
        }
        write!(&mut buffer[..CHUNK_HEADER_LEN], "{read:04X}\r\n")?;
        let end = CHUNK_HEADER_LEN + read;
        buffer[end..end + 2].copy_from_slice(b"\r\n");
        writer.write_all(&buffer[..end + 2])?;
    }
    let BodyFraming::Chunked { trailers } = body.framing() else {
        return Err(invalid_input_error("Body framing changed during encoding"));
    };
    writer.write_all(b"0\r\n")?;
    if let Some(trailers) = trailers {
        for (name, value) in trailers {
            if declared.contains(name) || allowed_undeclared_trailer(name) {
                encode_header(name, value, writer)?;
            }
        }
    }
    writer.write_all(b"\r\n")
}

fn forbidden_trailer(name: &HeaderName) -> bool {
    [
        AUTHORIZATION,
        CACHE_CONTROL,
        CONNECTION,
        CONTENT_DISPOSITION,
        CONTENT_ENCODING,
        CONTENT_LANGUAGE,
        CONTENT_LENGTH,
        CONTENT_LOCATION,
        CONTENT_RANGE,
        CONTENT_TYPE,
        COOKIE,
        DATE,
        EXPECT,
        EXPIRES,
        HOST,
        IF_MATCH,
        IF_MODIFIED_SINCE,
        IF_NONE_MATCH,
        IF_RANGE,
        IF_UNMODIFIED_SINCE,
        HeaderName::from_static("keep-alive"),
        LOCATION,
        MAX_FORWARDS,
        PROXY_AUTHENTICATE,
        PROXY_AUTHORIZATION,
        RANGE,
        RETRY_AFTER,
        SET_COOKIE,
        STRICT_TRANSPORT_SECURITY,
        TE,
        TRAILER,
        TRANSFER_ENCODING,
        UPGRADE,
        VARY,
        WWW_AUTHENTICATE,
    ]
    .contains(name)
}

fn allowed_undeclared_trailer(name: &HeaderName) -> bool {
    [
        ACCEPT_RANGES,
        HeaderName::from_static("content-digest"),
        ETAG,
        HeaderName::from_static("repr-digest"),
        HeaderName::from_static("server-timing"),
        HeaderName::from_static("signature"),
        HeaderName::from_static("signature-input"),
    ]
    .contains(name)
}

pub(crate) fn serialize_version(version: Version) -> Result<&'static str> {
    match version {
        Version::HTTP_10 => Ok("HTTP/1.0"),
        Version::HTTP_11 => Ok("HTTP/1.1"),
        _ => Err(invalid_input_error(format!(
            "HTTP version {version:?} is not supported"
        ))),
    }
}
