use crate::model::header::{
    AUTHORIZATION, CONNECTION, CONTENT_LENGTH, COOKIE, EXPECT, HOST, PROXY_AUTHORIZATION, TE,
    TRAILER, TRANSFER_ENCODING, UPGRADE,
};
use crate::model::{BodyFraming, BodySource, HeaderMap, HeaderName, HeaderValue, Version};
use crate::utils::invalid_input_error;
use std::io::{copy, Error, ErrorKind, Read, Result, Write};

pub(crate) fn encode_headers(headers: &HeaderMap, writer: &mut impl Write) -> Result<()> {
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

#[derive(Clone, Copy)]
pub(crate) enum BodyEncoding {
    Fixed(u64),
    Chunked,
}

pub(crate) fn encode_body_head(
    body: &impl BodySource,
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
        BodyFraming::Chunked { .. } => {
            encode_header(
                &TRANSFER_ENCODING,
                &HeaderValue::from_static("chunked"),
                writer,
            )?;
            BodyEncoding::Chunked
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
    if let BodyEncoding::Fixed(length) = framing {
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

    let mut buffer = [0; 4096];
    loop {
        let mut read = 0;
        while read < buffer.len() {
            // We try to avoid too small chunks
            let new_read = body.read(&mut buffer[read..])?;
            if new_read == 0 {
                break; // EOF
            }
            read += new_read;
        }
        if read == 0 {
            break;
        }
        write!(writer, "{read:X}\r\n")?;
        writer.write_all(&buffer[..read])?;
        writer.write_all(b"\r\n")?;
    }
    let BodyFraming::Chunked { trailers } = body.framing() else {
        return Err(invalid_input_error("Body framing changed during encoding"));
    };
    writer.write_all(b"0\r\n")?;
    if let Some(trailers) = trailers {
        const RESERVED_TRAILERS: [HeaderName; 12] = [
            AUTHORIZATION,
            CONNECTION,
            CONTENT_LENGTH,
            COOKIE,
            EXPECT,
            HOST,
            HeaderName::from_static("keep-alive"),
            PROXY_AUTHORIZATION,
            TE,
            TRAILER,
            TRANSFER_ENCODING,
            UPGRADE,
        ];
        for (name, value) in trailers {
            if !RESERVED_TRAILERS.contains(name) {
                encode_header(name, value, writer)?;
            }
        }
    }
    writer.write_all(b"\r\n")
}

pub(crate) fn serialize_version(version: Version) -> Result<&'static str> {
    match version {
        Version::HTTP_10 => Ok("HTTP/1.0"),
        Version::HTTP_11 => Ok("HTTP/1.1"),
        _ => Err(invalid_input_error(
            "HTTP version {version:?} is not supported",
        )),
    }
}
