# Contributing

1. For a new feature, open an issue first.
2. Keep one change to a pull request.
3. Run `cargo xtask check`: lint, unit tests and the e2e tests, which boot
   guests and need `/dev/kvm` or a Mac. CI only builds and unit-tests
   arm64 Linux, and does not run on macOS: for either, run it on a Mac,
   and from M3 on `cargo xtask e2e nested` too, whose guest runs the tests
   again on arm64's KVM.
4. Answer review by amending and force-pushing, so every commit passes.

## Commits

```
vmm: wait for a device server that is still starting

Scripts had to poll for the socket before starting omega-vmm.

Fixes #12
```

The subject is `<component>: <what changes>`, lower case, under 72
characters; the component is the crate, or its family, such as `pci` or
`e2e`; outside `crates/`, the directory. The body says why, wrapped at 72.
