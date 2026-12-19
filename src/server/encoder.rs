use crate::io::encoder::{
    encode_body_content, encode_body_head, encode_header, encode_headers, serialize_version,
};
use crate::model::header::{CONNECTION, CONTENT_LENGTH, TRAILER, TRANSFER_ENCODING};
use crate::model::{BodyFraming, BodySource, HeaderValue, Response, StatusCode, Version};
use std::io::{copy, Result, Write};

pub(crate) fn encode_response<W: Write>(
    response: &mut Response<impl BodySource>,
    mut writer: W,
    request_version: Version,
    close: bool,
) -> Result<W> {
    let status = response.status();
    let version = response.version();
    let version_str = serialize_version(version)?;
    let close_delimited = (request_version == Version::HTTP_10 || version == Version::HTTP_10)
        && matches!(response.body().framing(), BodyFraming::Chunked { .. });
    write!(&mut writer, "{version_str} {status}\r\n")?;
    if close || close_delimited {
        encode_header(&CONNECTION, &HeaderValue::from_static("close"), &mut writer)?;
    }
    let headers = response.headers_mut();
    for name in [CONNECTION, CONTENT_LENGTH, TRAILER, TRANSFER_ENCODING] {
        headers.remove(name);
    }
    encode_headers(headers, &mut writer)?;
    if close_delimited {
        writer.write_all(b"\r\n")?;
        copy(response.body_mut(), &mut writer)?;
    } else {
        let framing = encode_body_head(
            response.body_mut(),
            &mut writer,
            does_response_must_include_body(status),
        )?;
        encode_body_content(response.body_mut(), &mut writer, framing)?;
    }
    Ok(writer)
}

fn does_response_must_include_body(status: StatusCode) -> bool {
    !(status.is_informational()
        || status == StatusCode::NO_CONTENT
        || status == StatusCode::NOT_MODIFIED)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::header::ACCEPT;
    use std::io::empty;
    use std::str;

    #[test]
    fn encode_response_ok() -> Result<()> {
        let mut response = Response::builder()
            .header(ACCEPT, "application/json")
            .body(b"test test2".as_slice())
            .unwrap();
        let buffer = encode_response(&mut response, Vec::new(), Version::HTTP_11, false)?;
        assert_eq!(
            str::from_utf8(&buffer).unwrap(),
            "HTTP/1.1 200 OK\r\naccept: application/json\r\ncontent-length: 10\r\n\r\ntest test2"
        );
        Ok(())
    }

    #[test]
    fn encode_response_not_found() -> Result<()> {
        let mut response = Response::builder()
            .status(StatusCode::NOT_FOUND)
            .body(empty())
            .unwrap();
        let buffer = encode_response(&mut response, Vec::new(), Version::HTTP_11, false)?;
        assert_eq!(
            str::from_utf8(&buffer).unwrap(),
            "HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\n\r\n"
        );
        Ok(())
    }

    #[test]
    fn encode_response_custom_code() -> Result<()> {
        let mut response = Response::builder().status(499).body(empty()).unwrap();
        let buffer = encode_response(&mut response, Vec::new(), Version::HTTP_11, false)?;
        assert_eq!(
            str::from_utf8(&buffer).unwrap(),
            "HTTP/1.1 499 <unknown status code>\r\ncontent-length: 0\r\n\r\n"
        );
        Ok(())
    }

    #[test]
    fn http_2_not_serializable() {
        assert!(encode_response(
            &mut Response::builder()
                .version(Version::HTTP_2)
                .body(empty())
                .unwrap(),
            &mut Vec::new(),
            Version::HTTP_11,
            false,
        )
        .is_err());
    }
}
