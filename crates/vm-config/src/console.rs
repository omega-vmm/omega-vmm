use anyhow::Result;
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
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        match s {
            "tty" => Ok(Self::Tty),
            "off" => Ok(Self::Off),
            _ => match s.strip_prefix("file=") {
                Some(path) if !path.is_empty() => Ok(Self::File(path.into())),
                _ => Err("expected tty, file=PATH or off".into()),
            },
        }
    }
}
