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
| `cargo xtask e2e vm hotplug` | Runs those of the newer tests, described below, with `hotplug` in their names |
| `cargo xtask e2e nested` | Runs guests inside a guest. On a Mac, this also tests arm64 KVM |
| `cargo xtask e2e ubuntu` | Boots an Ubuntu cloud image |
| `cargo xtask fuzz` | Fuzzes what a guest or linked device controls, with cargo-fuzz |
| `cargo kani -p pcie-link -p vmm-pci` | Checks proofs of the bit-level PCI Express code, with Kani |
| `cargo xtask e2e bench --base omega-vmm` | Compares device performance with another build |

## Tests that boot guests

New ones are `#[test]`s in [`e2e/harness/tests/vm/`](../e2e/harness/tests/vm).
Each boots a VM of its own and does everything from the host:

```rust
let vm = Vm::boot("--root-port id=rp0")?;
vm.remote("plug rp0 --disk path=disk.img,serial=hot")?;
let disk = vm.eventually(|| vm.disk("hot"));
assert_eq!(vm.read(&format!("/sys/block/{disk}/size"))?, "2048");
vm.power_off()
```

Use `vm.eventually` for what the guest does in its own time, never a sleep.

`cargo test` leaves them out. `cargo xtask e2e vm` builds what they need and
runs them; what follows it chooses among them, as after `cargo test --`.

A test that fails prints the last of what the host, the guest, its console and
omega-vmm did, in order. All of it is in `build/e2e/`, a file for each VM.
