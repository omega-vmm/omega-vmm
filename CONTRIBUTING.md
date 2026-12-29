# Contributing

1. For a new feature, open an issue first.
2. Keep one change to a pull request.
3. Run `make check`: lint, unit tests and the e2e tests, which boot
   guests and need `/dev/kvm` or a Mac. For arm64, which CI only builds
   and unit-tests, also `make nested-e2e` on a Mac from M3 on: its guest
   runs the tests again on arm64's KVM.
4. Answer review by amending and force-pushing, so every commit passes.

## Commits

```
vmm: wait for a device server that is still starting

Scripts had to poll for the socket before starting omega-vmm.

Fixes #12
```

The subject is `<component>: <what changes>`, lower case, under 72
characters; the component is its directory. The body says why, wrapped at
72.
