use crate::model::{BodyFraming, BodySource};
use std::io::{Cursor, Error, ErrorKind, Read, Result};
use std::mem::replace;

const REPLAY_LIMIT: usize = 64 * 1024;

/// Keeps a bounded copy of a body as it is sent, for redirects that require it again.
pub(super) struct RedirectBody<B> {
    source: B,
    replay: Replay,
}

enum Replay {
    Unavailable,
    Recording(Vec<u8>),
    Replaying(Cursor<Vec<u8>>),
}

impl<B: BodySource> RedirectBody<B> {
    pub(super) fn new(source: B, record: bool) -> Self {
        let replay = if record
            && !matches!(source.framing(), BodyFraming::Fixed(length) if length > REPLAY_LIMIT as u64)
        {
            Replay::Recording(Vec::new())
        } else {
            Replay::Unavailable
        };
        Self { source, replay }
    }

    pub(super) fn rewind(&mut self) -> Result<()> {
        let bytes = match replace(&mut self.replay, Replay::Unavailable) {
            Replay::Recording(bytes) => bytes,
            Replay::Replaying(bytes) => bytes.into_inner(),
            Replay::Unavailable => {
                return Err(Error::new(
                    ErrorKind::Unsupported,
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
        if let Replay::Recording(bytes) = &mut self.replay {
            if read <= REPLAY_LIMIT - bytes.len() {
                bytes.extend_from_slice(&buf[..read]);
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
    use std::io::{copy, sink};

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
}
