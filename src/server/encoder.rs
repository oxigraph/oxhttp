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
    skip_body: bool,
    close: bool,
) -> Result<W> {
    let status = response.status();
    let version = response.version();
    let version_str = serialize_version(version)?;
    let skip_framing = status.is_informational()
        || matches!(status, StatusCode::NO_CONTENT | StatusCode::NOT_MODIFIED);
    let send_body = !skip_body && !skip_framing && status != StatusCode::RESET_CONTENT;
    let close_delimited = send_body
        && (request_version == Version::HTTP_10 || version == Version::HTTP_10)
        && matches!(response.body().framing(), BodyFraming::Chunked { .. });
    write!(&mut writer, "{version_str} {status}\r\n")?;
    if close || close_delimited {
        encode_header(&CONNECTION, &HeaderValue::from_static("close"), &mut writer)?;
    }
    let headers = response.headers_mut();
    for name in [CONNECTION, CONTENT_LENGTH, TRANSFER_ENCODING] {
        headers.remove(name);
    }
    encode_headers(
        headers.iter().filter(|&(name, _)| *name != TRAILER),
        &mut writer,
    )?;
    if close_delimited {
        writer.write_all(b"\r\n")?;
        copy(response.body_mut(), &mut writer)?;
    } else if send_body {
        let framing = encode_body_head(response.body(), response.headers(), &mut writer, true)?;
        encode_body_content(response.body_mut(), &mut writer, framing)?;
    } else {
        let length = if skip_framing {
            None
        } else if status == StatusCode::RESET_CONTENT {
            Some(0)
        } else if let BodyFraming::Fixed(length) = response.body().framing() {
            Some(length)
        } else {
            None
        };
        if let Some(length) = length {
            encode_header(&CONTENT_LENGTH, &HeaderValue::from(length), &mut writer)?;
        }
        writer.write_all(b"\r\n")?;
    }
    Ok(writer)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::header::{ACCEPT, TRAILER};
    use std::io::empty;
    use std::str;

    #[test]
    fn encode_response_ok() -> Result<()> {
        let mut response = Response::builder()
            .header(ACCEPT, "application/json")
            .body(b"test test2".as_slice())
            .unwrap();
        let buffer = encode_response(&mut response, Vec::new(), Version::HTTP_11, false, false)?;
        assert_eq!(
            str::from_utf8(&buffer).unwrap(),
            "HTTP/1.1 200 OK\r\naccept: application/json\r\ncontent-length: 10\r\n\r\ntest test2"
        );
        Ok(())
    }

    #[test]
    fn encode_response_custom_code() -> Result<()> {
        let mut response = Response::builder().status(499).body(empty()).unwrap();
        let buffer = encode_response(&mut response, Vec::new(), Version::HTTP_11, false, false)?;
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
            false,
        )
        .is_err());
    }

    #[test]
    fn bodyless_statuses_do_not_read_or_frame_the_supplied_body() -> Result<()> {
        struct UnreadBody;

        impl std::io::Read for UnreadBody {
            fn read(&mut self, _: &mut [u8]) -> Result<usize> {
                panic!("bodyless responses must not read the body")
            }
        }

        impl BodySource for UnreadBody {
            fn framing(&self) -> BodyFraming<'_> {
                panic!("bodyless responses must not inspect the body's framing")
            }
        }

        for (status, version, framing_headers) in [
            (StatusCode::CONTINUE, Version::HTTP_11, ""),
            (StatusCode::NO_CONTENT, Version::HTTP_10, ""),
            (
                StatusCode::RESET_CONTENT,
                Version::HTTP_11,
                "content-length: 0\r\n",
            ),
            (StatusCode::NOT_MODIFIED, Version::HTTP_11, ""),
        ] {
            let mut response = Response::builder()
                .status(status)
                .header(CONTENT_LENGTH, "5")
                .header(TRANSFER_ENCODING, "chunked")
                .header(TRAILER, "example")
                .body(UnreadBody)
                .unwrap();
            let wire = encode_response(&mut response, Vec::new(), version, false, false)?;
            assert_eq!(
                str::from_utf8(&wire).unwrap(),
                format!("HTTP/1.1 {status}\r\n{framing_headers}\r\n")
            );
        }
        Ok(())
    }
}
