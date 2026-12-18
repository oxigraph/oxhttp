use std::io::{Error, Result, Write};
use std::sync::{Arc, OnceLock};

/// Coordinates the provisional response with the first write of the final response.
#[derive(Clone, Debug, Default)]
pub(super) struct PendingContinue(Arc<OnceLock<Result<()>>>);

impl PendingContinue {
    pub(super) fn is_pending(&self) -> bool {
        self.0.get().is_none()
    }

    pub(super) fn finish(&self, action: impl FnOnce() -> Result<()>) -> Result<()> {
        match self.0.get_or_init(action) {
            Ok(()) => Ok(()),
            Err(error) => Err(if let Some(code) = error.raw_os_error() {
                Error::from_raw_os_error(code)
            } else {
                Error::new(error.kind(), error.to_string())
            }),
        }
    }
}

pub(super) struct FinalResponseWriter<'a, W> {
    pub(super) stream: W,
    pub(super) pending_continue: Option<&'a PendingContinue>,
}

impl<W: Write> Write for FinalResponseWriter<'_, W> {
    fn write(&mut self, buf: &[u8]) -> Result<usize> {
        if let Some(pending) = self.pending_continue {
            // Wait if a body read is already sending 100 Continue.
            pending.finish(|| Ok(()))?;
            self.pending_continue = None;
        }
        self.stream.write(buf)
    }

    fn flush(&mut self) -> Result<()> {
        self.stream.flush()
    }
}
