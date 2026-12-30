use anyhow::{Result, bail};
use std::path::PathBuf;
use std::str::FromStr;

/// Where a console goes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConsoleOutput {
    /// stdin and stdout.
    Tty,
    File(PathBuf),
    Off,
}

impl FromStr for ConsoleOutput {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        match s {
            "tty" => Ok(Self::Tty),
            "off" => Ok(Self::Off),
            _ => match s.strip_prefix("file=") {
                Some(path) if !path.is_empty() => Ok(Self::File(path.into())),
                _ => bail!("expected tty, file=PATH or off"),
            },
        }
    }
}
