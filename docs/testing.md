# Testing

`cargo xtask check` runs the linters, the unit tests and the end-to-end tests.
Run it before you open a pull request. The end-to-end tests boot guests, so
they need `/dev/kvm` or an Apple silicon Mac. `cargo xtask help` lists every
task.

| Command | What it does |
| --- | --- |
| `cargo test` | Unit and conformance tests, without a VM |
| `cargo xtask e2e` | Boots guests to test topology, devices, metrics and reboots |
| `cargo xtask e2e virtio` | Runs one of those tests |
| `cargo xtask e2e nested` | Runs guests inside a guest. On a Mac, this also tests arm64 KVM |
| `cargo xtask e2e ubuntu` | Boots an Ubuntu cloud image |
| `cargo xtask fuzz` | Fuzzes what a guest or linked device controls, with cargo-fuzz |
| `cargo kani -p pcie-link -p vmm-pci` | Checks proofs of the bit-level PCI Express code, with Kani |
| `cargo xtask e2e bench --base omega-vmm` | Compares device performance with another build |
