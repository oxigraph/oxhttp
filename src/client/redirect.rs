use crate::model::{BodyFraming, BodySource, StatusCode};
use crate::utils::unsupported_error;
use std::io::{Cursor, Read, Result};
use std::mem::replace;

const REPLAY_LIMIT: usize = 64 * 1024;

pub(super) fn is_redirect(status: StatusCode) -> bool {
    matches!(
        status,
        StatusCode::MOVED_PERMANENTLY
            | StatusCode::FOUND
            | StatusCode::SEE_OTHER
            | StatusCode::TEMPORARY_REDIRECT
            | StatusCode::PERMANENT_REDIRECT
    )
}

/// Keeps a bounded copy of a body as it is sent, for redirects that require it again.
pub(super) struct RedirectBody<B> {
    source: B,
    replay: Replay,
}

enum Replay {
    Unavailable,
    Recording {
        bytes: Vec<u8>,
        remaining: Option<u64>,
    },
    Replaying(Cursor<Vec<u8>>),
}

impl<B: BodySource> RedirectBody<B> {
    pub(super) fn new(source: B, record: bool) -> Self {
        let replay = match record.then(|| source.framing()) {
            Some(BodyFraming::Fixed(length)) if length <= REPLAY_LIMIT as u64 => {
                Replay::Recording {
                    bytes: Vec::new(),
                    remaining: Some(length),
                }
            }
            Some(BodyFraming::Chunked { .. }) => Replay::Recording {
                bytes: Vec::new(),
                remaining: None,
            },
            _ => Replay::Unavailable,
        };
        Self { source, replay }
    }

    pub(super) fn rewind(&mut self) -> Result<()> {
        let bytes = match replace(&mut self.replay, Replay::Unavailable) {
            Replay::Recording { bytes, remaining } => {
                if remaining != Some(0) {
                    return Err(unsupported_error(
                        "Cannot follow a redirect with an incomplete request body",
                    ));
                }
                bytes
            }
            Replay::Replaying(bytes) => bytes.into_inner(),
            Replay::Unavailable => {
                return Err(unsupported_error(
                    "Cannot follow a redirect with a request body larger than 64 KiB",
                ))
            }
        };
        self.replay = Replay::Replaying(Cursor::new(bytes));
        Ok(())
    }
}

impl<B: BodySource> Read for RedirectBody<B> {
    #[inline]
    fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        if let Replay::Replaying(bytes) = &mut self.replay {
            return bytes.read(buf);
        }
        let read = self.source.read(buf)?;
        if let Replay::Recording { bytes, remaining } = &mut self.replay {
            if read <= REPLAY_LIMIT - bytes.len() {
                bytes.extend_from_slice(&buf[..read]);
                if let Some(remaining) = remaining {
                    *remaining = remaining.saturating_sub(read as u64);
                } else if read == 0 && !buf.is_empty() {
                    *remaining = Some(0);
                }
            } else {
                self.replay = Replay::Unavailable;
            }
        }
        Ok(read)
    }
}

impl<B: BodySource> BodySource for RedirectBody<B> {
    fn framing(&self) -> BodyFraming<'_> {
        match (&self.replay, self.source.framing()) {
            (Replay::Replaying(bytes), BodyFraming::Fixed(_)) => bytes.framing(),
            // The original chunked source holds any trailers received at EOF.
            (_, framing) => framing,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{HeaderMap, HeaderValue};
    use std::io::{copy, sink, ErrorKind};

    struct Stream<'a> {
        bytes: &'a [u8],
        trailers: HeaderMap,
    }

    impl Read for Stream<'_> {
        fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
            self.bytes.read(buf)
        }
    }

    impl BodySource for Stream<'_> {
        fn framing(&self) -> BodyFraming<'_> {
            BodyFraming::Chunked {
                trailers: self.bytes.is_empty().then_some(&self.trailers),
            }
        }
    }

    #[test]
    fn replays_chunked_body_with_trailers() -> Result<()> {
        let mut trailers = HeaderMap::new();
        trailers.insert("x-check", HeaderValue::from_static("yes"));
        let mut body = RedirectBody::new(
            Stream {
                bytes: b"chunked",
                trailers,
            },
            true,
        );
        assert_eq!(copy(&mut body, &mut sink())?, 7);
        for _ in 0..2 {
            body.rewind()?;
            let mut replayed = Vec::new();
            body.read_to_end(&mut replayed)?;
            assert_eq!(replayed, b"chunked");
        }
        let BodyFraming::Chunked { trailers } = body.framing() else {
            panic!("The replay changed the body framing");
        };
        assert_eq!(trailers.unwrap()["x-check"], "yes");
        Ok(())
    }

    #[test]
    fn refuses_to_replay_bodies_larger_than_the_buffer() -> Result<()> {
        let payload = vec![b'x'; REPLAY_LIMIT + 1];
        let mut fixed = RedirectBody::new(payload.as_slice(), true);
        assert_eq!(fixed.rewind().unwrap_err().kind(), ErrorKind::Unsupported);
        let mut chunked = RedirectBody::new(
            Stream {
                bytes: &payload,
                trailers: HeaderMap::new(),
            },
            true,
        );
        assert_eq!(copy(&mut chunked, &mut sink())?, payload.len() as u64);
        assert_eq!(chunked.rewind().unwrap_err().kind(), ErrorKind::Unsupported);
        Ok(())
    }

    #[test]
    fn refuses_to_replay_an_interrupted_upload() -> Result<()> {
        let mut body = RedirectBody::new(b"body".as_slice(), true);
        body.read_exact(&mut [0])?;
        assert_eq!(body.rewind().unwrap_err().kind(), ErrorKind::Unsupported);
        Ok(())
    }
}
