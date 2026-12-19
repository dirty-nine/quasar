pub mod activity;
pub mod adapters;
pub mod backup;
pub mod cancel;
pub mod compressor;
pub mod estimate;
pub mod index;
pub mod links;
pub mod metadata;
pub mod pipeline;
pub mod presets;
pub mod quality;
pub mod scan;
pub mod scheduler;
pub mod tool_paths;
pub mod tool;
pub mod types;
pub use types::*;

/// Errors from the scanner and index.
#[derive(Debug)]
pub enum Error {
    Io(std::io::Error),
    Sqlite(rusqlite::Error),
    /// A sidecar tool is missing or failed; the message says which and why.
    Tool(String),
    /// A known, expected condition under which the file is left as it is
    /// (animated WebP, APNG, technique not enabled, codec that cannot be
    /// re-encoded, pngquant quality floor not reachable, ...). The pipeline
    /// reports it as `Outcome::Skipped(reason)` rather than a failure.
    Skip(SkipReason, String),
    /// Backup zip creation, verification or restore refused or failed; the
    /// message says why (not enough space, file changed since the scan,
    /// damaged zip, unsafe entry name, ...).
    Backup(String),
    /// The work was cancelled through the ambient
    /// [`cancel::CancelToken`]: a running sidecar was killed (or never
    /// started). Not a failure of the file; the original is untouched.
    Cancelled,
    /// The scheduler's journal cannot be written, read or resumed.
    Journal(String),
}

impl Error {
    /// Builds a [`Error::Skip`].
    pub fn skip(reason: SkipReason, msg: impl Into<String>) -> Error {
        Error::Skip(reason, msg.into())
    }

    /// The skip reason when this error is an expected skip condition.
    pub fn skip_reason(&self) -> Option<SkipReason> {
        match self {
            Error::Skip(r, _) => Some(*r),
            _ => None,
        }
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Io(e) => write!(f, "io error: {e}"),
            Error::Sqlite(e) => write!(f, "index error: {e}"),
            Error::Tool(m) => write!(f, "{m}"),
            Error::Skip(_, m) => write!(f, "{m}"),
            Error::Backup(m) => write!(f, "{m}"),
            Error::Cancelled => write!(f, "cancelled"),
            Error::Journal(m) => write!(f, "{m}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Io(e)
    }
}

impl From<rusqlite::Error> for Error {
    fn from(e: rusqlite::Error) -> Self {
        Error::Sqlite(e)
    }
}

pub type Result<T> = std::result::Result<T, Error>;
