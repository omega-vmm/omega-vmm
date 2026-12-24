//! The ACPI power button, as the input device Linux makes of it.

use crate::check::{ok, step};
use anyhow::{Context, Result};
use e2e_protocol::step::POWER;
use std::fs::{self, File};
use std::io::Read;

const EV_KEY: u16 = 1;
const KEY_POWER: u16 = 116;

pub fn run() -> Result<()> {
    let mut events = File::open(event_device()?)?;
    step(POWER);
    // struct input_event: a 16-byte time, type, code and value.
    let mut event = [0; 24];
    loop {
        events.read_exact(&mut event)?;
        let field = |at: usize| u16::from_ne_bytes([event[at], event[at + 1]]);
        if (field(16), field(18), event[20]) == (EV_KEY, KEY_POWER, 1) {
            ok("the power button was pressed");
            return Ok(());
        }
    }
}

fn event_device() -> Result<String> {
    for input in fs::read_dir("/sys/class/input")? {
        let input = input?;
        let name = fs::read_to_string(input.path().join("device/name"));
        if name.is_ok_and(|n| n.trim() == "Power Button") {
            return Ok(format!("/dev/input/{}", input.file_name().display()));
        }
    }
    None.context("no power button")
}
