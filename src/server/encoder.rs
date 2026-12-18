use crate::io::encoder::{encode_body, encode_headers, serialize_version};
use crate::model::{BodySource, Response, StatusCode};
use std::io::{Result, Write};

pub(crate) fn encode_response<W: Write>(
    response: &mut Response<impl BodySource>,
    mut writer: W,
    close: bool,
) -> Result<W> {
    let status = response.status();
    let version_str = serialize_version(response.version())?;
    write!(&mut writer, "{version_str} {status}\r\n")?;
    if close {
        writer.write_all(b"connection: close\r\n")?;
    }
    encode_headers(response.headers(), &mut writer)?;
    let must_include_body = does_response_must_include_body(response.status());
    encode_body(response.body_mut(), &mut writer, must_include_body)?;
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
    use crate::model::Version;
    use std::io::empty;
    use std::str;

    #[test]
    fn encode_response_ok() -> Result<()> {
        let mut response = Response::builder()
            .header(ACCEPT, "application/json")
            .body(b"test test2".as_slice())
            .unwrap();
        let buffer = encode_response(&mut response, Vec::new(), false)?;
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
        let buffer = encode_response(&mut response, Vec::new(), false)?;
        assert_eq!(
            str::from_utf8(&buffer).unwrap(),
            "HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\n\r\n"
        );
        Ok(())
    }

    #[test]
    fn encode_response_custom_code() -> Result<()> {
        let mut response = Response::builder().status(499).body(empty()).unwrap();
        let buffer = encode_response(&mut response, Vec::new(), false)?;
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
            false,
        )
        .is_err());
    }
}
