# CLAUDE.md

omega-vmm, a KVM VMM, and its libraries; [README.md](README.md) gives the
layout, [CONTRIBUTING.md](CONTRIBUTING.md) pull requests and commits.
Design notes live in each component's header comment.

- `make check` lints, tests and runs the e2e tests, which boot guests and
  need `/dev/kvm`; `make test` alone needs no VM.
- `make vfio-e2e` binds a host PCI device to VFIO with
  `tools/vfio-bind.sh`: never without being asked.
