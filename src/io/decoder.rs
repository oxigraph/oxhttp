use crate::model::header::{CONNECTION, CONTENT_LENGTH, TRANSFER_ENCODING};
use crate::model::{HeaderMap, HeaderName, HeaderValue, Version};
use crate::utils::invalid_data_error;
use httparse::Header;
use std::cmp::min;
use std::io::{BufRead, Error, ErrorKind, Read, Result, Take};

pub(crate) const DEFAULT_SIZE: usize = 1024;
const MAX_HEADER_SIZE: u64 = 8 * 1024;

pub(crate) fn read_header_bytes_into(reader: impl BufRead, buffer: &mut Vec<u8>) -> Result<()> {
    let mut reader = reader.take(2 * MAX_HEADER_SIZE - buffer.len() as u64);
    loop {
        let read = reader.read_until(b'\n', buffer);
        if buffer.len() > (MAX_HEADER_SIZE as usize) {
            return Err(invalid_data_error("The headers size must fit in 8kb"));
        }
        if read? == 0 {
            return Err(Error::new(
                ErrorKind::ConnectionAborted,
                if buffer.is_empty() {
                    "Empty HTTP request"
                } else {
                    "Interrupted HTTP request"
                },
            ));
        }
        // We normalize line ends to plain \n
        if buffer.ends_with(b"\r\n") {
            buffer.pop();
            buffer.pop();
            buffer.push(b'\n')
        }
        if buffer.ends_with(b"\n\n") {
            return Ok(());
        }
    }
}

pub(crate) enum TransferFraming {
    Fixed(u64),
    Chunked,
}

pub(crate) fn validate_transfer_encoding(version: Version, headers: &HeaderMap) -> Result<()> {
    if version == Version::HTTP_10 && headers.contains_key(TRANSFER_ENCODING) {
        return Err(invalid_data_error(
            "Transfer-Encoding is not allowed in HTTP/1.0 messages",
        ));
    }
    Ok(())
}

pub(crate) fn transfer_framing(headers: &mut HeaderMap) -> Result<Option<TransferFraming>> {
    let Some(transfer_encoding) = unique_header(headers, &TRANSFER_ENCODING)? else {
        return Ok(content_length(headers)?.map(TransferFraming::Fixed));
    };
    if headers.contains_key(CONTENT_LENGTH) {
        return Err(invalid_data_error(
            "Transfer-Encoding and Content-Length should not be set at the same time",
        ));
    }
    if transfer_encoding.as_ref().eq_ignore_ascii_case(b"chunked") {
        return Ok(Some(TransferFraming::Chunked));
    }
    Err(invalid_data_error(format!(
        "Transfer-Encoding: {} is not supported",
        transfer_encoding.to_str().map_err(invalid_data_error)?
    )))
}

fn content_length(headers: &mut HeaderMap) -> Result<Option<u64>> {
    let Some(first) = headers.get(CONTENT_LENGTH) else {
        return Ok(None);
    };
    let fields = headers.get_all(CONTENT_LENGTH);
    let normalize = first.as_bytes().contains(&b',') || fields.iter().nth(1).is_some();
    let mut length = None;
    for field in fields {
        let value = field.to_str().map_err(invalid_data_error)?;
        for member in value.split(',') {
            let member = member.trim_matches(&[' ', '\t'][..]);
            if member.is_empty() {
                continue;
            }
            if member.starts_with('+') {
                return Err(invalid_data_error("Invalid Content-Length value"));
            }
            let parsed = member.parse::<u64>().map_err(invalid_data_error)?;
            if length
                .replace(parsed)
                .is_some_and(|length| length != parsed)
            {
                return Err(invalid_data_error("Conflicting Content-Length values"));
            }
        }
    }
    let length = length.ok_or_else(|| invalid_data_error("Empty Content-Length value"))?;
    if normalize {
        headers.insert(CONTENT_LENGTH, HeaderValue::from(length));
    }
    Ok(Some(length))
}

pub(crate) fn read_fixed_body(
    content: &mut Take<impl Read>,
    total_len: u64,
    buf: &mut [u8],
) -> Result<usize> {
    if buf.is_empty() || content.limit() == 0 {
        return Ok(0);
    }
    let read = content.read(buf)?;
    if read == 0 {
        let consumed_len = total_len - content.limit();
        return Err(Error::new(
            ErrorKind::ConnectionAborted,
            format!("The body was expected to contain {total_len} bytes but we have been able to only read {consumed_len}"),
        ));
    }
    Ok(read)
}

pub(crate) fn decode_headers(from: &[Header<'_>], to: &mut HeaderMap) -> Result<()> {
    for header in from {
        to.try_append(
            HeaderName::try_from(header.name)
                .map_err(|e| invalid_data_error(format!("Invalid header name: {e}")))?,
            HeaderValue::try_from(header.value)
                .map_err(|e| invalid_data_error(format!("Invalid header value: {e}")))?,
        )
        .map_err(|e| invalid_data_error(format!("Too many headers: {e}")))?;
    }
    Ok(())
}

pub(crate) fn unique_header<'a>(
    headers: &'a HeaderMap,
    name: &HeaderName,
) -> Result<Option<&'a HeaderValue>> {
    let mut headers = headers.get_all(name).iter();
    let value = headers.next();
    if headers.next().is_some() {
        return Err(invalid_data_error(format!("{name} must be set only once")));
    }
    Ok(value)
}

pub(crate) fn has_connection_token(headers: &HeaderMap, token: &str) -> bool {
    comma_separated_header_values(headers, &CONNECTION)
        .any(|option| option.eq_ignore_ascii_case(token.as_bytes()))
}

/// Splits header values on commas without interpreting quoted strings.
pub(crate) fn comma_separated_header_values<'a>(
    headers: &'a HeaderMap,
    name: &HeaderName,
) -> impl Iterator<Item = &'a [u8]> {
    headers
        .get_all(name)
        .into_iter()
        .flat_map(|value| value.as_bytes().split(|byte| *byte == b','))
        .filter_map(|mut member| {
            while let [b' ' | b'\t', rest @ ..] = member {
                member = rest;
            }
            while let [rest @ .., b' ' | b'\t'] = member {
                member = rest;
            }
            (!member.is_empty()).then_some(member)
        })
}

/// Tracks chunk framing as bytes arrive from a caller-supplied reader.
pub(crate) struct ChunkedDecoder {
    buffer: Vec<u8>,
    is_start: bool,
    chunk_position: usize,
    chunk_size: usize,
    trailers: Option<HeaderMap>,
}

impl ChunkedDecoder {
    pub(crate) fn new() -> Self {
        Self {
            buffer: Vec::with_capacity(DEFAULT_SIZE),
            is_start: true,
            chunk_position: 0,
            chunk_size: 0,
            trailers: None,
        }
    }

    #[inline]
    pub(crate) fn trailers(&self) -> Option<&HeaderMap> {
        self.trailers.as_ref()
    }

    pub(crate) fn read(&mut self, reader: &mut impl BufRead, buf: &mut [u8]) -> Result<usize> {
        loop {
            // In case we still have data
            if self.chunk_position < self.chunk_size {
                let inner_buf = reader.fill_buf()?;
                if inner_buf.is_empty() {
                    return Err(invalid_data_error(
                        "Unexpected stream end in the middle of a chunked content",
                    ));
                }
                let size = min(
                    min(buf.len(), inner_buf.len()),
                    self.chunk_size - self.chunk_position,
                );
                buf[..size].copy_from_slice(&inner_buf[..size]);
                reader.consume(size);
                self.chunk_position += size;
                return Ok(size);
            }

            if self.is_start {
                self.is_start = false;
            } else if self.trailers.is_some() {
                return Ok(0); // We already read the trailers, it means we have finished reading
            } else {
                // chunk end
                self.buffer.clear();
                reader.take(2).read_until(b'\n', &mut self.buffer)?;
                if self.buffer != b"\r\n" && self.buffer != b"\n" {
                    return Err(invalid_data_error("Invalid chunked element end"));
                }
            }

            // We load a new chunk
            self.buffer.clear();
            (&mut *reader)
                .take(2 * MAX_HEADER_SIZE)
                .read_until(b'\n', &mut self.buffer)?;
            if self.buffer.len() > (MAX_HEADER_SIZE as usize) {
                return Err(invalid_data_error("The chunk size size must fit in 8kb"));
            }
            self.chunk_position = 0;
            let Ok(httparse::Status::Complete((read, chunk_size))) =
                httparse::parse_chunk_size(&self.buffer)
            else {
                return Err(invalid_data_error("Invalid chunked header"));
            };
            if read != self.buffer.len() {
                return Err(invalid_data_error("Chunked header containing a line jump"));
            }
            self.chunk_size = chunk_size.try_into().map_err(invalid_data_error)?;

            if self.chunk_size == 0 {
                // we read the trailers
                let mut reader = reader.take(2 * MAX_HEADER_SIZE); // Makes sure we do not buffer too much
                self.buffer.clear();
                self.buffer.push(b'\n');
                loop {
                    if reader.read_until(b'\n', &mut self.buffer)? == 0 {
                        return Err(invalid_data_error("Missing chunked encoding end"));
                    }
                    if self.buffer.len() > (MAX_HEADER_SIZE as usize) {
                        return Err(invalid_data_error("The trailers size must fit in 8kb"));
                    }

                    if self.buffer.ends_with(b"\r\n") {
                        self.buffer.pop();
                        self.buffer.pop();
                        self.buffer.push(b'\n')
                    }
                    if self.buffer.ends_with(b"\n\n") {
                        break; // end of buffer
                    }
                }
                let mut trailers = [httparse::EMPTY_HEADER; DEFAULT_SIZE];
                let httparse::Status::Complete((read, parsed_trailers)) =
                    httparse::parse_headers(&self.buffer[1..], &mut trailers)
                        .map_err(invalid_data_error)?
                else {
                    return Err(invalid_data_error(
                        "Partial HTTP headers containing two line jumps",
                    ));
                };
                if read != self.buffer.len() - 1 {
                    return Err(invalid_data_error(
                        "Invalid data at the end of the trailer section",
                    ));
                }
                let mut trailers = HeaderMap::new();
                decode_headers(parsed_trailers, &mut trailers)?;
                self.trailers = Some(trailers);
                return Ok(0);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_equal_content_lengths() -> Result<()> {
        for values in [["4, 4", "4"], ["004", "4"], ["4, \t, 004", "4,"]] {
            let mut headers = HeaderMap::new();
            for value in values {
                headers.append(CONTENT_LENGTH, HeaderValue::from_static(value));
            }
            assert!(matches!(
                transfer_framing(&mut headers)?,
                Some(TransferFraming::Fixed(4))
            ));
            assert_eq!(headers.get_all(CONTENT_LENGTH).iter().count(), 1);
            assert_eq!(headers[CONTENT_LENGTH], "4");
        }
        Ok(())
    }

    #[test]
    fn rejects_invalid_content_lengths() {
        for value in [
            "+4",
            "-0",
            "",
            ", \t,",
            "4 4",
            "4, +4",
            "4, 5",
            "18446744073709551616",
        ] {
            let mut headers = HeaderMap::new();
            headers.insert(CONTENT_LENGTH, HeaderValue::from_static(value));
            let Err(error) = transfer_framing(&mut headers) else {
                panic!("Invalid Content-Length accepted: {value:?}");
            };
            assert_eq!(error.kind(), ErrorKind::InvalidData);
        }
    }
}
