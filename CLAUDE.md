# CLAUDE.md

omega-vmm, a KVM VMM, and its libraries; [README.md](README.md) gives the
layout, [CONTRIBUTING.md](CONTRIBUTING.md) pull requests and commits.
Design notes live in each component's header comment.

- `cargo xtask check` lints, tests and runs the e2e tests, which boot guests
  and need `/dev/kvm`; `cargo test` alone needs no VM.
- `tools/vfio-bind.sh` takes a PCI device from the host: never run it
  without being asked.
