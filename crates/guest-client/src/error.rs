use std::{fmt, io};

/// Why the guest did not do as asked.
#[derive(Debug)]
#[non_exhaustive]
pub enum ClientError {
    /// The agent says why it could not. It is there for other requests.
    Refused(String),
    /// The agent is not there, or did not answer in time or as it should.
    Lost(io::Error),
    /// There is more than the bytes a `Client` takes at once.
    TooLong(usize),
}

impl fmt::Display for ClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Refused(why) => f.write_str(why),
            Self::Lost(e) => write!(f, "the guest's agent: {e}"),
            Self::TooLong(max) => write!(f, "the guest has more than {max} bytes to give"),
        }
    }
}

impl std::error::Error for ClientError {}

impl From<io::Error> for ClientError {
    fn from(e: io::Error) -> Self {
        Self::Lost(e)
    }
}
