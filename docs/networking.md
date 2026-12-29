# Networking

## Linux

Give the guest a tap interface:

```sh
examples/ubuntu.sh --net tap=tap0
```

Taps support multiple queues, and checksum and segmentation offloads.

## macOS

macOS has no tap interfaces. Instead, `--net socket=PATH` connects to a
network helper over a Unix datagram socket, with one Ethernet frame in each
datagram. Such an interface has one queue and no offloads. It works on Linux
too.

[gvproxy](https://github.com/containers/gvisor-tap-vsock) gives the guest a
private network with DHCP and outbound access:

```sh
gvproxy -listen unix:///tmp/network.sock -listen-vfkit unixgram:///tmp/net.sock &
examples/ubuntu.sh --net socket=/tmp/net.sock
```

[vmnet-helper](https://github.com/nirs/vmnet-helper) shares a network with the
host and other guests. On macOS 15 it needs root:

```sh
sudo /opt/vmnet-helper/bin/vmnet-helper --socket /tmp/net.sock &
examples/ubuntu.sh --net socket=/tmp/net.sock
```
