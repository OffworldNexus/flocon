//! Errors of the store: either an answer (an errno the caller expects), or the
//! database failing.

use std::io;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// An ordinary refusal, such as `ENOENT` or `ENOTEMPTY`.
    #[error("{}", io::Error::from_raw_os_error(*.0))]
    Errno(i32),
    /// The database failed. What it did is unknown, so the store stops.
    #[error("database: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("{0}")]
    Io(#[from] io::Error),
    /// The file is not an image this version can open.
    #[error("{0}")]
    Image(String),
}

pub type Result<T> = std::result::Result<T, Error>;

/// Shorthand to refuse an operation.
pub fn refuse<T>(errno: i32) -> Result<T> {
    Err(Error::Errno(errno))
}

impl From<Error> for io::Error {
    fn from(e: Error) -> Self {
        match e {
            Error::Errno(n) => io::Error::from_raw_os_error(n),
            Error::Io(e) if e.raw_os_error().is_some() => e,
            _ => io::Error::from_raw_os_error(libc::EIO),
        }
    }
}
