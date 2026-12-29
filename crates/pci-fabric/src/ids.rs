use pci::config_space::PciId;

const VENDOR: u16 = 0x1234;

pub(crate) const HOST_BRIDGE: PciId = PciId {
    vendor: VENDOR,
    device: 0x0e00,
    class: 0x0006_0000,
    revision: 1,
};

pub(crate) const ROOT_PORT: PciId = PciId {
    device: 0x0e01,
    class: 0x0006_0400,
    ..HOST_BRIDGE
};

pub(crate) const UPSTREAM_PORT: PciId = PciId {
    device: 0x0e02,
    ..ROOT_PORT
};

pub(crate) const DOWNSTREAM_PORT: PciId = PciId {
    device: 0x0e03,
    ..ROOT_PORT
};
