//! The wall clock. With ACPI, Linux on arm64 sets its own from EFI's
//! `GetTime` alone: that is a few instructions the guest runs (`efi.rs`),
//! which read the host's from the one register here.

use std::time::{Duration, SystemTime};
use vm_device::DeviceMmio;
use vm_device::bus::{MmioAddress, MmioAddressOffset};

#[derive(Clone, Copy, Debug)]
pub(super) struct Clock;

impl DeviceMmio for Clock {
    /// UTC as the first half of an `EFI_TIME`. It ends at the second, and
    /// the other half is zero, so that no two reads need agree.
    fn mmio_read(&self, _: MmioAddress, offset: MmioAddressOffset, data: &mut [u8]) {
        let now = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or(Duration::ZERO);
        let time = efi_time(now.as_secs());
        let from = time.iter().skip(offset as usize);
        data.fill(0);
        for (to, from) in data.iter_mut().zip(from) {
            *to = *from;
        }
    }

    fn mmio_write(&self, _: MmioAddress, _: MmioAddressOffset, _: &[u8]) {}
}

/// `EFI_TIME`'s year, month, day, hour, minute and second, and a pad, at
/// `seconds` since 1970.
const fn efi_time(seconds: u64) -> [u8; 8] {
    const DAY: u64 = 24 * 60 * 60;
    /// In 400 years, after which the calendar repeats.
    const ERA: u64 = 146_097;
    /// From 1 March of year 0, so that a leap day ends its year.
    const EPOCH: u64 = 719_468;
    let days = seconds / DAY + EPOCH;
    let day = days % ERA;
    let year = (day - day / 1460 + day / 36_524 - day / (ERA - 1)) / 365;
    let day = day - (365 * year + year / 4 - year / 100);
    // Months from March, of 153 days in each five.
    let month = (5 * day + 2) / 153;
    let day = day - (153 * month + 2) / 5 + 1;
    let (month, next_year) = if month < 10 {
        (month + 3, 0)
    } else {
        (month - 9, 1)
    };
    let year = ((days / ERA * 400 + year + next_year) as u16).to_le_bytes();
    let time = seconds % DAY;
    [
        year[0],
        year[1],
        month as u8,
        day as u8,
        (time / 3600) as u8,
        (time / 60 % 60) as u8,
        (time % 60) as u8,
        0,
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_calendar() {
        let at = |seconds| {
            let [y0, y1, rest @ .., pad] = efi_time(seconds);
            assert_eq!(pad, 0);
            (u16::from_le_bytes([y0, y1]), rest)
        };
        // By `date -u -d @N`.
        assert_eq!(at(0), (1970, [1, 1, 0, 0, 0]));
        assert_eq!(at(951_782_399), (2000, [2, 28, 23, 59, 59]));
        assert_eq!(at(951_782_400), (2000, [2, 29, 0, 0, 0]));
        assert_eq!(at(951_868_800), (2000, [3, 1, 0, 0, 0]));
        assert_eq!(at(1_735_689_599), (2024, [12, 31, 23, 59, 59]));
        assert_eq!(at(4_107_542_400), (2100, [3, 1, 0, 0, 0]));
    }

    #[test]
    fn a_read_is_of_the_register_or_zero() {
        let read = |offset, len| {
            let mut data = vec![0xff; len];
            Clock.mmio_read(MmioAddress(0), offset, &mut data);
            data
        };
        let year = read(0, 8);
        assert!(u16::from_le_bytes([year[0], year[1]]) > 2024);
        assert_eq!(read(1, 1), year[1..2]);
        assert_eq!(read(4, 8)[4..], [0; 4]);
        assert_eq!(read(8, 4), [0; 4]);
    }
}
