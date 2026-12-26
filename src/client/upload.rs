use super::decoder::read_response_head;
use super::encoder::encode_request_head;
use super::redirect::is_redirect;
use super::stream::ConnectionReader;
use crate::io::decoder::{has_connection_token, DEFAULT_SIZE};
use crate::io::encoder::{encode_body_content, BodyEncoding};
use crate::io::BUFFER_CAPACITY;
use crate::model::header::LOCATION;
use crate::model::response::Parts;
use crate::model::{BodySource, Request};
use std::io::{BufWriter, ErrorKind, Result, Write};
use std::time::{Duration, Instant};

const UPLOAD_WRITE_INTERVAL: Duration = Duration::from_millis(10);

/// Returns the final response head and whether the whole request was sent.
pub(super) fn send_request(
    request: &mut Request<impl BodySource>,
    stream: &mut ConnectionReader,
    timeout: Option<Duration>,
) -> Result<(Parts, bool)> {
    let framing = {
        let mut writer = BufWriter::with_capacity(BUFFER_CAPACITY, stream.writer());
        let framing = encode_request_head(request, &mut writer)?;
        if matches!(framing, BodyEncoding::Fixed(0)) {
            writer.into_inner().map_err(|error| error.into_error())?;
            return Ok((read_response_head(stream, &mut Vec::new())?, true));
        }
        writer.flush()?;
        framing
    };

    // Let a blocked write periodically return control to the response reader.
    let interval = timeout.map_or(UPLOAD_WRITE_INTERVAL, |timeout| {
        UPLOAD_WRITE_INTERVAL.min(timeout)
    });
    stream.set_timeouts(Some(interval))?;
    stream.set_read_without_flushing(true);
    let mut writer = UploadWriter {
        stream,
        buffer: Vec::with_capacity(DEFAULT_SIZE),
        response: None,
        timeout,
    };
    let sent = writer
        .check_response()
        .and_then(|_| encode_body_content(request.body_mut(), &mut writer, framing))
        .and_then(|()| writer.flush());
    if sent.is_err() && writer.response.is_none() {
        let _ = writer.check_response();
    }
    let UploadWriter {
        stream,
        mut buffer,
        response,
        ..
    } = writer;
    let finished = sent.is_ok();
    stream.set_timeouts(timeout)?;
    if finished {
        stream.set_read_without_flushing(false);
    } else {
        stream.stop_upload();
    }
    if let Some(response) = response {
        return Ok((response, finished));
    }
    sent?;
    Ok((read_response_head(stream, &mut buffer)?, true))
}

struct UploadWriter<'a> {
    stream: &'a mut ConnectionReader,
    buffer: Vec<u8>,
    response: Option<Parts>,
    timeout: Option<Duration>,
}

impl UploadWriter<'_> {
    fn check_response(&mut self) -> Result<()> {
        if self.response.is_none() {
            self.stream.tcp_stream().set_nonblocking(true)?;
            let response = read_response_head(self.stream, &mut self.buffer);
            self.stream.tcp_stream().set_nonblocking(false)?;
            match response {
                Ok(response) => self.response = Some(response),
                Err(error) if error.kind() == ErrorKind::WouldBlock => return Ok(()),
                Err(error) => return Err(error),
            }
        }
        if self.response.as_ref().is_some_and(|head| {
            head.status.is_client_error()
                || head.status.is_server_error()
                || (is_redirect(head.status)
                    && head.headers.contains_key(LOCATION)
                    && has_connection_token(&head.headers, "close"))
        }) {
            return Err(ErrorKind::ConnectionAborted.into());
        }
        Ok(())
    }

    fn write_with_monitoring<T>(
        &mut self,
        mut send: impl FnMut(&mut dyn Write) -> Result<T>,
    ) -> Result<T> {
        let start = Instant::now();
        loop {
            self.check_response()?;
            match send(self.stream.writer()) {
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(error)
                    if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
                {
                    if self
                        .timeout
                        .is_some_and(|timeout| start.elapsed() >= timeout)
                    {
                        return Err(ErrorKind::TimedOut.into());
                    }
                }
                result => return result,
            }
        }
    }
}

impl Write for UploadWriter<'_> {
    #[inline]
    fn write(&mut self, buf: &[u8]) -> Result<usize> {
        self.write_with_monitoring(|writer| writer.write(buf))
    }

    #[inline]
    fn flush(&mut self) -> Result<()> {
        self.write_with_monitoring(|writer| writer.flush())
    }
}
