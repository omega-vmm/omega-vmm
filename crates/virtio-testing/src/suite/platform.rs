//! What `virtio_spec::platform` asks of every device beyond virtio 1.4.

use crate::Virtio;
use crate::driver::ACK_DRIVER;
use pci_testing::Function;
use virtio_bindings::virtio_config::VIRTIO_F_ACCESS_PLATFORM;
use virtio_spec::features::bit;
use virtio_spec::platform::REQUIRED;

pub fn offers_what_it_requires<F: Function>(dev: &Virtio<F>) {
    let offered = dev.driver().device_features();
    assert_eq!(offered & REQUIRED, REQUIRED);
}

pub fn refuses_to_start_without_access_platform<F: Function>(dev: &Virtio<F>) {
    let mut d = dev.driver();
    d.set_status(ACK_DRIVER);
    assert!(!d.negotiate(dev.features & !bit(VIRTIO_F_ACCESS_PLATFORM)));
    assert_eq!(d.status(), ACK_DRIVER);
}

/// The platform tests for the device `$virtio` describes.
#[macro_export]
macro_rules! virtio_platform_tests {
    ($virtio:expr) => {
        mod virtio_platform {
            use super::*;

            $crate::tests!(platform, &$virtio;
                offers_what_it_requires,
                refuses_to_start_without_access_platform,
            );
        }
    };
}
