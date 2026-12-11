/// Errors from the audio pipeline.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// A Windows API call failed.
    #[error("{context}: {source}")]
    Windows {
        context: &'static str,
        #[source]
        source: windows::core::Error,
    },
    /// `ActivateAudioInterfaceAsync` did not complete in time.
    #[error("audio interface activation timed out")]
    ActivationTimeout,
    /// A capture buffer had an unexpected layout.
    #[error("capture buffer is misaligned or has an unexpected size")]
    BadCaptureBuffer,
    /// The encoder's AudioSpecificConfig is missing or malformed.
    #[error("bad or missing AudioSpecificConfig")]
    BadAudioSpecificConfig,
    /// The encoder produced something other than AAC-LC 48 kHz stereo.
    #[error("encoder produced an unexpected format: {0}")]
    UnexpectedEncoderFormat(&'static str),
    /// The audio thread could not be started or exited during start-up.
    #[error("audio thread failed to start")]
    ThreadStart(#[source] std::io::Error),
    /// The audio thread stopped before reporting that it was ready.
    #[error("audio thread exited during start-up")]
    ThreadExited,
}

/// Attaches a static context string to a `windows` error.
pub(crate) trait Context<T> {
    fn ctx(self, context: &'static str) -> Result<T, Error>;
}

impl<T> Context<T> for windows::core::Result<T> {
    fn ctx(self, context: &'static str) -> Result<T, Error> {
        self.map_err(|source| Error::Windows { context, source })
    }
}
