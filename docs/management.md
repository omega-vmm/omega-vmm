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

## Metrics

`GET /v1/metrics` serves metrics for Prometheus. They cover vCPU exits, disk
request latency, network, disk and virtqueue traffic, PCI Express errors,
blocked DMA and reboots, and on Linux the statistics that KVM keeps.

## Reboots

When the guest resets, the VM boots again. Pass `--no-reboot` to exit
with status 1 instead.
