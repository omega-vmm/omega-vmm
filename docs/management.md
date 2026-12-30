# Managing a VM

Start omega-vmm with `--api-socket PATH` to serve a REST API on a Unix
socket. `omega-remote` is its command-line client:

```sh
omega-vmm --api-socket /tmp/vm.sock ... &

omega-remote --api-socket /tmp/vm.sock info       # print the VM as JSON
omega-remote --api-socket /tmp/vm.sock ports      # list the hot-plug ports
omega-remote --api-socket /tmp/vm.sock shutdown   # press the power button
```

Any HTTP client works too:

```sh
curl --unix-socket /tmp/vm.sock http://localhost/v1/vm
```

## Configuration files

`omega-remote info` prints a VM in the same JSON that `omega-vmm --config`
reads. See [`examples/vm.json`](../examples/vm.json).

## Memory hot-plug

With `--memory-hotplug max=SIZE`, a running guest's memory can grow to SIZE
and shrink to what it booted with:

```sh
omega-vmm --memory 1G --memory-hotplug max=8G --api-socket /tmp/vm.sock ... &

omega-remote --api-socket /tmp/vm.sock memory 6G   # wait until it has 6 GiB
omega-remote --api-socket /tmp/vm.sock memory      # print what it has
```

The guest needs Linux 5.16, or on arm64 5.18, with `virtio_mem`, and has to
put new memory online. Boot it with `memhp_default_state=online_movable`:
Linux otherwise puts data there that it cannot move, and gives back less.

- A guest cannot take more than was requested, but it may keep what it has when
  that is more. Do not ask it to go below what it uses, or it may run out of
  memory.
- What the guest gives back is freed on the host at once.
- A device passed through without an IOMMU in the guest pins all that is
  plugged in.
- A guest that reboots starts with its boot memory, then plugs in what was
  last requested.
- An x86-64 guest that boots with 64 GiB or more may plug memory in and out in
  units of 2 GiB. Request multiples of that.
- It cannot be combined with virtio-fs or `--iommu intel`.

## Metrics

`GET /v1/metrics` serves metrics for Prometheus. They cover vCPU exits, disk
request latency, network, disk and virtqueue traffic, PCI Express errors,
blocked DMA, hot-plugged memory and reboots.

## Reboots

When the guest resets, the VM boots again. Pass `--no-reboot` to exit
with status 1 instead.
