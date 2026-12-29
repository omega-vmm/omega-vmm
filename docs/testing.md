# Testing

`make check` runs the linters, the unit tests and the end-to-end tests. Run it
before you open a pull request. The end-to-end tests boot guests, so they need
`/dev/kvm` or an Apple silicon Mac.

| Command | What it does |
| --- | --- |
| `make test` | Unit and conformance tests, without a VM |
| `make e2e` | Boots guests to test topology, devices, metrics and reboots |
| `make nested-e2e` | Runs guests inside a guest. On a Mac, this also tests arm64 KVM |
| `make ubuntu-e2e` | Boots an Ubuntu cloud image |
| `make fuzz` | Fuzzes what a guest or linked device controls, with cargo-fuzz |
| `make prove` | Checks proofs of the bit-level PCI Express code, with Kani |
| `make bench BASE=omega-vmm` | Compares device performance with another build |

## Testing passthrough

`make vfio-e2e` tests a host NVIDIA GPU through NVIDIA's driver. The first
command takes the GPU away from the host:

```sh
sudo tools/vfio-bind.sh 0000:01:00.0
make vfio-e2e DEVICE=0000:01:00.0
```
