# Sharing directories

On Linux, a guest can mount a directory of the host with virtio-fs. A server
that speaks vhost-user has the files. omega-vmm is tested with
[virtiofsd](https://gitlab.com/virtio-fs/virtiofsd), which Debian 13 and
Ubuntu 24.04 have in a package of its name:

```sh
sudo /usr/libexec/virtiofsd --socket-path /tmp/fs.sock --shared-dir /srv/share &
sudo examples/ubuntu.sh --fs socket=/tmp/fs.sock,tag=share
```

The user who runs omega-vmm must be able to connect to the socket. In the
guest:

```sh
sudo mount -t virtiofs share /mnt
```

The tag has 1 to 36 bytes. `queues=N` asks for more than one request queue, of
a server that has them; virtiofsd has one.

To plug a file system into a running VM, start the VM with
`--shared-memory`:

```sh
omega-remote --api-socket /tmp/api.sock plug rp0 --fs socket=/tmp/fs.sock,tag=share
```

Guest memory does not use huge pages in a VM that has a file system or
`--shared-memory`.

## What to trust

The server can read and write all of the guest's memory, and no IOMMU
confines it. omega-vmm therefore refuses a file system below a root port with
`iommu=on`.

omega-vmm expects each answer from the server within 5 seconds. A server that
exits, breaks the protocol or takes longer is given up for good, and the VM
goes on. The log says so, and the metric `virtio_device_needs_reset_total`
counts it. Linux waits forever for what it has asked of the file system.

To replace such a file system, unplug it and plug in another, while nothing in
the guest waits for it: Linux otherwise does not let go of the device until it
reboots. It must be below a root port for that.

DAX, migration and reconnecting to a server are not supported.
