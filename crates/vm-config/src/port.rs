use crate::Device;
use serde::{Deserialize, Serialize};
use std::fmt;

/// A port as `GET /v1/ports/{id}` gives it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Status {
    pub id: String,
    pub address: Option<String>,
    pub slot: u16,
    pub buses: Option<[u8; 2]>,
    pub state: State,
    pub device: Option<Device>,
}

/// The state of a port's slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Empty,
    /// Powered, link up.
    On,
    /// Occupied, powered off.
    Off,
    /// Attention button pressed; the guest has yet to power the slot off.
    Ejecting,
}

impl fmt::Display for State {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Empty => "empty",
            Self::On => "on",
            Self::Off => "off",
            Self::Ejecting => "ejecting",
        })
    }
}
