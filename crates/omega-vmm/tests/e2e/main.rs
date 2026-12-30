//! Tests that boot guests: each starts omega-vmm on a guest of its own, and
//! looks at what the guest makes of it with commands in the guest's shell.
//! `cargo xtask e2e` runs them.

mod vm;

use guest_client::{Start, Status, User};
use pci_testing::pattern;
use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::{UnixDatagram, UnixListener};
use std::path::PathBuf;
#[cfg(any(target_os = "linux", target_arch = "aarch64"))]
use std::process::Child;
use std::process::Command;
use std::thread;
#[cfg(target_os = "linux")]
use std::time::Instant;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use vm::{Vm, build};
use vmm_sys_util::tempdir::TempDir;
use vmm_sys_util::tempfile::TempFile;

const X86_64: bool = cfg!(target_arch = "x86_64");
const SECTORS: u64 = 4096;

/// A disk's image, of `SECTORS`, that starts with `text`.
fn image(text: &str) -> TempFile {
    let file = TempFile::new().unwrap();
    file.as_file().write_all(text.as_bytes()).unwrap();
    file.as_file().set_len(SECTORS << 9).unwrap();
    file
}

/// `--disk` for an `image` of its serial number, `serial`.
fn disk(image: &TempFile, serial: &str) -> String {
    format!("--disk path={},serial={serial}", image.as_path().display())
}

/// Waits for the disk with `serial`; its directory in sysfs.
#[track_caller]
fn find(vm: &Vm, serial: &str) -> String {
    let file = vm.wait(&format!("grep -lsx {serial} /sys/block/*/serial"));
    vm.sh(&format!("dirname $(realpath {file})"))
}

/// Waits for the disk with `serial`, below the port at `port`, and reads it
/// past the page cache: it starts with its serial number.
#[track_caller]
fn check_disk(vm: &Vm, serial: &str, port: &str) {
    let dir = find(vm, serial);
    assert!(dir.contains(&format!("/0000:{port}/")), "{dir}");
    let text = vm.sh(&format!(
        "dd if=/dev/$(basename {dir}) bs=4096 count=1 iflag=direct 2>/dev/null | head -c {}",
        serial.len()
    ));
    assert_eq!(text, serial);
}

#[track_caller]
fn wait_gone(vm: &Vm, serial: &str) {
    vm.wait(&format!("! grep -sqx {serial} /sys/block/*/serial"));
}

/// That omega-vmm exits rather than run a guest with `args`, and says `why`.
#[cfg(not(all(target_arch = "x86_64", target_os = "linux")))]
#[track_caller]
fn assert_refused(args: &str, why: &str) {
    let out = Command::new(vm::program("omega-vmm"))
        .arg("--kernel")
        .arg(build().join("vmlinuz"))
        .args(args.split_whitespace())
        .output()
        .unwrap();
    let error = String::from_utf8(out.stderr).unwrap();
    assert!(!out.status.success() && error.contains(why), "{error}");
}

#[test]
fn date_is_the_hosts() {
    let vm = Vm::boot("");
    let guest: u64 = vm.sh("date +%s").parse().unwrap();
    let host = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    assert!(guest.abs_diff(host.as_secs()) <= 5, "{guest}, not {host:?}");
    vm.power_off();
}

#[test]
fn cpu_topology_and_numa() {
    let dies = if X86_64 { 2 } else { 1 };
    // Those of a socket, and in all.
    let (socket, all) = (4 * dies, 8 * dies);
    let image = image("");
    let vm = Vm::boot(&format!(
        "--cpus sockets=2,dies={dies},cores=2,threads=2 \
         --numa cpus=0-{},memory=512M,distances=10:31 \
         --numa cpus={socket}-{},memory=512M,distances=31:10 \
         --root-port id=rp0 --root-port id=rp1,numa=1,iommu=on {},bus=rp1",
        socket - 1,
        all - 1,
        disk(&image, "far")
    ));
    // The last CPU, and those it shares each thing with.
    let last = |n: usize| format!("{}-{}", all - n, all - 1);
    let cpu = format!("/sys/devices/system/cpu/cpu{}", all - 1);
    let read = |file: &str| vm.sh(&format!("cat {file}"));
    let shared = |level| {
        vm.sh(&format!(
            "cd {cpu}/cache; cat $(dirname $(grep -lx {level} */level | tail -n 1))/shared_cpu_list"
        ))
    };
    assert_eq!(vm.sh("nproc"), all.to_string());
    assert_eq!(
        read(&format!("{cpu}/topology/thread_siblings_list")),
        last(2)
    );
    assert_eq!(
        read(&format!("{cpu}/topology/core_siblings_list")),
        last(socket)
    );
    assert_eq!(shared(2), last(2));
    if X86_64 {
        assert_eq!(read(&format!("{cpu}/topology/die_id")), "1");
        let model = |cpuinfo: &str| {
            let mut lines = cpuinfo.lines();
            lines
                .find(|l| l.starts_with("model name"))
                .map(str::to_owned)
        };
        let host = fs::read_to_string("/proc/cpuinfo").unwrap();
        assert_eq!(model(&read("/proc/cpuinfo")), model(&host));
        // On some arm64 hosts Linux shows none: docs/platforms.md.
        assert_eq!(shared(3), last(4));
    }

    let node = "/sys/devices/system/node/node1";
    assert_eq!(read(&format!("{node}/cpulist")), last(socket));
    assert_eq!(read(&format!("{node}/distance")), "31 10");
    let far = find(&vm, "far");
    assert_eq!(read(&format!("{far}/device/../numa_node")), "1");
    vm.power_off();
}

/// Through Linux's driver, then through VFIO, to see the IOMMU keep the
/// device to what is mapped for it, then through Linux's driver again.
#[test]
fn disk_behind_an_iommu() {
    let image = image("");
    let vm = Vm::boot(&format!(
        "--cpus 2 --root-port id=rp0,iommu=on {},bus=rp0",
        disk(&image, "vmm0")
    ));
    vm.sh(&format!(
        "e2e-guest virtio-blk --serial vmm0 --sectors {SECTORS}"
    ));
    vm.assert_counted(&[
        r#"op="read"} "#,
        r#"op="write"} "#,
        "virtio_blk_request_duration_seconds_count{",
        r#"virtio_queue_notifications_total{device="disk "#,
        r#"virtio_queue_used_total{device="disk "#,
        r#"virtio_queue_interrupts_total{device="disk "#,
    ]);
    vm.power_off();
}

/// What the guest discards or zeroes is freed on the host, if it may be, and
/// nothing else changes.
#[test]
fn disk_blocks_are_freed() {
    const MIB: usize = 1 << 20;
    const LEN: usize = 2 * MIB;
    let mut want = vec![0xa5; 16 * MIB];
    let image = TempFile::new().unwrap();
    image.as_file().write_all(&want).unwrap();
    let vm = Vm::boot(&disk(&image, "vmm0"));
    let dev = vm.sh(&format!("basename {}", find(&vm, "vmm0")));
    let blocks = || {
        image.as_file().sync_all().unwrap();
        image.as_file().metadata().unwrap().blocks() * 512
    };
    // From the middle of a block to the middle of another, but for a discard.
    for (at, frees, command) in [
        (
            2 * MIB,
            true,
            format!("blkdiscard -o {} -l {LEN} /dev/{dev}", 2 * MIB),
        ),
        (
            6 * MIB + 512,
            true,
            format!("e2e-guest zero /dev/{dev} {} {LEN} --free", 6 * MIB + 512),
        ),
        (
            10 * MIB + 512,
            false,
            format!("e2e-guest zero /dev/{dev} {} {LEN}", 10 * MIB + 512),
        ),
    ] {
        let before = blocks();
        vm.sh(&command);
        let freed = before.saturating_sub(blocks());
        // The file system may need a block to keep track.
        let whole = LEN as u64 - 16384..=LEN as u64;
        assert!(
            if frees {
                whole.contains(&freed)
            } else {
                freed == 0
            },
            "{command}: {freed}"
        );
        let data = fs::read(image.as_path()).unwrap();
        if command.starts_with("blkdiscard") {
            // What a discard leaves is undefined.
            want[at..at + LEN].copy_from_slice(&data[at..at + LEN]);
        } else {
            want[at..at + LEN].fill(0);
        }
        assert!(data == want, "{command}: the rest of the disk changed");
    }
    vm.assert_counted(&[r#"op="discard"} "#, r#"op="write_zeroes"} "#]);
    vm.power_off();
}

#[test]
fn memory_hotplug() {
    let image = image("vmm0");
    check_memory_hotplug(&disk(&image, "vmm0"));
}

/// VFIO maps what comes for a device that does its own DMA, and lets go of
/// what goes, with an IOMMU or without.
#[cfg(target_os = "linux")]
#[test]
#[ignore = "nested_guests_have_disks runs it in a guest"]
fn guest_memory_hotplug() {
    for iommu in ["on", "off"] {
        check_memory_hotplug(&format!(
            "--root-port id=rp0,iommu={iommu} --vfio device=0000:01:00.0,bus=rp0"
        ));
    }
}

/// Memory comes, is used, for the DMA of the disk that `args` give too, and
/// goes back to the host; a guest that reboots has what was last requested.
fn check_memory_hotplug(args: &str) {
    let mut vm = Vm::boot_to_reboot(&format!("--memory 512M --memory-hotplug max=2560M {args}"));
    // For Linux to keep nothing there that it cannot move.
    let prepare = "echo online_movable > /sys/devices/system/memory/auto_online_blocks";
    let total = |vm: &Vm| -> u64 {
        let kib = vm.sh("awk '/^MemTotal/ {print $2}' /proc/meminfo");
        kib.parse::<u64>().unwrap() / 1024
    };
    // On macOS less when that is short of memory, and compresses some.
    let resident = |vm: &Vm| -> u64 {
        // busybox's ps, in a guest, takes no process.
        let script = format!(
            "ps -o rss= -p {0} 2>/dev/null || awk '/^VmRSS/ {{print $2}}' /proc/{0}/status",
            vm.pid()
        );
        let out = Command::new("sh").args(["-c", &script]).output().unwrap();
        let kib = String::from_utf8(out.stdout).unwrap();
        kib.trim().parse::<u64>().unwrap() / 1024
    };
    vm.sh(prepare);
    assert!(total(&vm) < 512);
    vm.remote("memory 2560M").unwrap();
    assert!(total(&vm) > 2300);

    // More than it booted with; Linux has the disk write to what came.
    vm.wait("test -b /dev/vda");
    vm.sh("mkdir /m && mount -t tmpfs -o size=2G tmpfs /m");
    vm.sh("dd if=/dev/zero of=/m/file bs=1M count=1024 2>/dev/null");
    vm.sh("dd if=/dev/vda of=/m/disk bs=2M iflag=direct 2>/dev/null && cmp /dev/vda /m/disk");
    let used = resident(&vm);
    assert!(used > 1024 || cfg!(target_os = "macos"), "{used} MiB");
    vm.sh("cmp -n 1073741824 /m/file /dev/zero && umount /m");
    vm.remote("memory 512M").unwrap();
    assert!(total(&vm) < 512);
    // What it booted with, all touched by now, and what omega-vmm needs.
    let left = resident(&vm);
    assert!(left < 800, "{left} MiB of {used}");
    assert!(vm.metrics().contains("virtio_mem_plugged_bytes 0\n"));

    vm.remote("memory 1G").unwrap();
    let boot = vm.agent.boot_id().unwrap();
    vm.stop("reboot");
    vm.wait_boot(&boot);
    vm.remote("memory 1G").unwrap();
    // The guest has it plugged in a moment before it can use the last of it.
    vm.wait("awk '/^MemTotal/ {exit $2 < 900 * 1024}' /proc/meminfo");
    let refused = vm.remote("memory 3G").unwrap_err();
    assert!(refused.contains("from 512M to 2560M"), "{refused}");
    vm.power_off();
}

/// Reads more from a virtio-rng than it gives a request, twice, and again
/// from another, plugged in once the first is out.
#[test]
fn rng() {
    const CURRENT: &str = "/sys/class/misc/hw_random/rng_current";
    let vm = Vm::boot("--root-port id=rp0,iommu=on --root-port id=rp1 --rng bus=rp0");
    let check = || {
        vm.wait(&format!("grep '^virtio_rng' {CURRENT}"));
        let read = || {
            vm.sh("dd if=/dev/hwrng of=/tmp/rng bs=64 count=128 iflag=fullblock 2>/dev/null");
            assert_eq!(vm.sh("wc -c </tmp/rng"), "8192");
            vm.sh("md5sum /tmp/rng")
        };
        assert_ne!(read(), read());
    };
    check();
    vm.remote("unplug rp0").unwrap();
    vm.wait(&format!("! grep '^virtio_rng' {CURRENT}"));
    vm.remote("plug rp1 --rng").unwrap();
    check();
    vm.power_off();
}

/// virtiofsd, serving the directory `share` in `dir` to one VM.
#[cfg(target_os = "linux")]
struct Virtiofsd {
    process: Child,
    dir: TempDir,
}

#[cfg(target_os = "linux")]
impl Virtiofsd {
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let (share, socket) = (dir.as_path().join("share"), dir.as_path().join("fs"));
        fs::create_dir_all(&share).unwrap();
        // It takes root to confine itself.
        let process = Command::new("/usr/libexec/virtiofsd")
            .args(["--sandbox", "none", "--socket-path"])
            .arg(&socket)
            .arg("--shared-dir")
            .arg(share)
            .spawn()
            .expect("virtiofsd, of the package of that name");
        let deadline = Instant::now() + Duration::from_secs(10);
        while !socket.exists() {
            assert!(Instant::now() < deadline, "virtiofsd does not listen");
            thread::sleep(Duration::from_millis(10));
        }
        Self { process, dir }
    }

    fn flag(&self) -> String {
        let socket = self.dir.as_path().join("fs");
        format!("--fs socket={},tag=share", socket.display())
    }

    /// Mounts it once the guest has it, and copies a file from the host's
    /// side of it to the guest's, and back, each larger than a request.
    #[track_caller]
    fn check(&self, vm: &Vm) {
        let share = self.dir.as_path().join("share");
        let data = pattern(3, 4 << 20);
        fs::write(share.join("host"), &data).unwrap();
        vm.wait("mkdir -p /tmp/share && mount -t virtiofs share /tmp/share");
        vm.sh("cd /tmp/share && cp host /tmp/copy && mkdir dir && cp /tmp/copy dir/guest && sync");
        let back = fs::read(share.join("dir/guest")).unwrap();
        assert!(back == data, "{} bytes back, or others", back.len());
    }
}

#[cfg(target_os = "linux")]
impl Drop for Virtiofsd {
    fn drop(&mut self) {
        // It ends by itself once its VM has.
        drop(self.process.kill());
        drop(self.process.wait());
    }
}

/// On the root bus, where nothing is plugged in; the same server goes on
/// after a reboot.
#[cfg(target_os = "linux")]
#[test]
fn virtio_fs() {
    let server = Virtiofsd::new();
    let mut vm = Vm::boot_to_reboot(&format!("--cpus 2 {}", server.flag()));
    server.check(&vm);
    let boot = vm.agent.boot_id().unwrap();
    vm.stop("reboot");
    vm.wait_boot(&boot);
    vm.sh("mkdir -p /tmp/share && mount -t virtiofs share /tmp/share");
    vm.sh("cd /tmp/share && cmp host dir/guest && rm -r dir");
    vm.sh("umount /tmp/share");
    server.check(&vm);
    vm.power_off();
}

/// One is unplugged, and the server of the next dies: that has to be
/// unplugged too, as Linux does nothing about a device that needs a reset.
#[cfg(target_os = "linux")]
#[test]
fn virtio_fs_comes_and_goes() {
    const GONE: &str = "! test -e /sys/bus/pci/devices/0000:01:00.0";
    let vm = Vm::boot("--shared-memory --root-port id=rp0");
    let plug = || {
        let server = Virtiofsd::new();
        vm.remote(&format!("plug rp0 {}", server.flag())).unwrap();
        server.check(&vm);
        server
    };
    let server = plug();
    vm.sh("umount /tmp/share");
    vm.remote("unplug rp0").unwrap();
    vm.wait(GONE);
    drop(server);

    drop(plug());
    let deadline = Instant::now() + Duration::from_secs(10);
    let needs_reset = r#"virtio_device_needs_reset_total{device="fs share"} 1"#;
    while !vm.metrics().contains(needs_reset) {
        assert!(Instant::now() < deadline, "it has noticed nothing");
        thread::sleep(Duration::from_millis(10));
    }
    vm.remote("unplug rp0").unwrap();
    vm.wait(GONE);
    let error = vm.try_sh("ls /tmp/share").unwrap_err();
    assert!(error.contains("not connected"), "{error}");
    vm.sh("umount /tmp/share");

    let _server = plug();
    vm.power_off();
}

/// Pings the other end of the guest's network, with full-size frames too.
#[track_caller]
fn check_net(vm: &Vm) {
    vm.sh("ip addr add 198.18.0.2/24 dev eth0");
    for ping in ["-c 50 -i 0.01", "-c 3 -s 1472"] {
        vm.sh(&format!(
            "ping -W 5 {ping} 198.18.0.1 | tee /dev/stderr | grep ' 0% packet loss'"
        ));
    }
    vm.assert_counted(&[
        "virtio_net_receive_packets_total{",
        "virtio_net_receive_bytes_total{",
        "virtio_net_transmit_packets_total{",
        "virtio_net_transmit_bytes_total{",
    ]);
}

/// A socket in `dir` for `--net` with a host behind it that answers pings,
/// whatever its address.
fn pingable(dir: &TempDir) -> PathBuf {
    let path = dir.as_path().join("net");
    let socket = UnixDatagram::bind(&path).unwrap();
    thread::spawn(move || {
        let mut frame = [0; 2048];
        while let Ok((len, from)) = socket.recv_from(&mut frame) {
            // An ICMP echo request in IPv4 without options.
            if len < 42 || frame[12..15] != [8, 0, 0x45] || frame[23] != 1 || frame[34] != 8 {
                continue;
            }
            let (to, by) = frame.split_at_mut(6);
            to.swap_with_slice(&mut by[..6]);
            let (from_ip, to_ip) = frame[26..34].split_at_mut(4);
            from_ip.swap_with_slice(to_ip);
            // A reply is type 0, which the checksum makes up for.
            frame[34] = 0;
            let (sum, carry) = u16::from_be_bytes([frame[36], frame[37]]).overflowing_add(0x800);
            frame[36..38].copy_from_slice(&(sum + u16::from(carry)).to_be_bytes());
            drop(socket.send_to(&frame[..len], from.as_pathname().unwrap()));
        }
    });
    path
}

#[test]
fn net_on_a_socket() {
    let dir = TempDir::new().unwrap();
    let socket = pingable(&dir);
    let vm = Vm::boot(&format!(
        "--cpus 2 --root-port id=rp0 --net socket={},bus=rp0",
        socket.display()
    ));
    vm.sh("ip link set eth0 up && arp -s 198.18.0.1 02:00:00:00:00:01 -i eth0");
    check_net(&vm);
    vm.power_off();
}

/// On omega-mq0 of tools/tap-pair.sh, which no other test may use: they run
/// at the same time.
#[cfg(target_os = "linux")]
#[test]
fn net_on_a_tap() {
    // Of 4 queue pairs a guest of 2 vCPUs uses 2.
    let vm = Vm::boot("--cpus 2 --root-port id=rp0 --net tap=omega-mq0,queues=4,bus=rp0");
    vm.sh("ip link set eth0 up");
    check_net(&vm);
    let queues = fs::read_dir("/sys/class/net/omega-mq0/queues").unwrap();
    let names = queues.map(|q| q.unwrap().file_name().into_string().unwrap());
    assert_eq!(names.filter(|name| name.starts_with("rx-")).count(), 2);
    vm.power_off();

    // And the same tap with one.
    let vm = Vm::boot("--root-port id=rp0 --net tap=omega-mq0,bus=rp0");
    vm.sh("ip link set eth0 up");
    check_net(&vm);
    vm.power_off();
}

/// 1 MiB each way, on a connection of the host's and one of the guest's.
#[test]
fn vsock() {
    const LEN: usize = 1 << 20;
    let vm = Vm::boot("--cpus 2");
    let (file, data) = ("/tmp/data".as_ref(), pattern(11, LEN));
    vm.agent.write(file, None, &data).unwrap();
    let back = vm.agent.read(file).unwrap();
    assert!(back == data, "{} bytes back, or others", back.len());

    let listener = UnixListener::bind(format!("{}_1234", vm.path("vsock").display())).unwrap();
    let echo = thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        io::copy(&mut (&stream).take(LEN as u64), &mut &stream).unwrap();
    });
    // It checks what comes back.
    vm.sh("e2e-guest vsock-send 1234");
    echo.join().unwrap();
    vm.power_off();
}

#[test]
fn agent_runs_a_users_process() {
    let vm = Vm::boot("");
    let run = |script: &str| {
        let start = Start {
            command: ["sh", "-c", script].map(str::to_owned).into(),
            user: Some(User {
                uid: 1000,
                gid: 1001,
            }),
            ..Start::default()
        };
        vm.agent.run(start).unwrap()
    };
    assert_eq!(run("id -u; id -g; id -G").stdout, b"1000\n1001\n1001\n");
    assert_ne!(run("reboot -f").status, Status::Exited(0));
    vm.power_off();
}

/// `_OSC` grants what the root ports have, of all that Linux asks for.
#[test]
fn linux_controls_pci_express() {
    let vm = Vm::boot("--root-port id=rp0");
    vm.sh("dmesg | grep -F 'OS now controls [PCIeHotplug PME AER PCIeCapability]'");
    vm.power_off();
}

/// Each port of a hierarchy reports its own errors, and no other's.
#[test]
fn port_errors() {
    let vm = Vm::boot("--cpus 2 --root-port id=rp0 --switch id=sw0,bus=rp0,ports=2");
    for (id, at, error, severity, name) in [
        ("rp0", "00:01.0", "receiver-error", "correctable", "RxErr"),
        ("sw0.0", "02:00.0", "bad-tlp", "correctable", "BadTLP"),
        (
            "sw0.1",
            "02:01.0",
            "completion-timeout",
            "nonfatal",
            "CmpltTO",
        ),
    ] {
        vm.remote(&format!("inject-error {id} {error}")).unwrap();
        let counts = format!("/sys/bus/pci/devices/0000:{at}/aer_dev_{severity}");
        vm.wait(&format!("grep -x '{name} 1' {counts}"));
    }
    let total = "cat /sys/bus/pci/devices/*/aer_dev_* | awk '/^TOTAL/ { n += $2 } END { print n }'";
    assert_eq!(vm.sh(total), "3");
    vm.assert_counted(&[
        r#"pcie_port_errors_total{port="sw0.0",error="bad-tlp"} 1"#,
        r#"{reason="mmio",device="pci_config",access="read"}"#,
    ]);
    vm.power_off();
}

/// Buses are numbered as they are found: below the first root port is a
/// switch's upstream port, on bus 1, and its downstream ports, on bus 2.
#[test]
fn hotplug_a_disk() {
    let (first, second) = (image("first"), image("second"));
    let vm = Vm::boot(
        "--root-port id=rp0 --switch id=sw0,bus=rp0,ports=2 --switch id=sw1,bus=sw0.1,ports=2",
    );
    vm.remote(&format!("plug sw1.1 {}", disk(&first, "first")))
        .unwrap();
    check_disk(&vm, "first", "02:01.0");

    let plug_second = format!("plug sw1.1 {}", disk(&second, "second"));
    let refused = vm.remote(&plug_second).unwrap_err();
    assert!(refused.contains("sw1.1 is occupied"), "{refused}");
    check_disk(&vm, "first", "02:01.0");

    vm.remote("unplug sw1.1").unwrap();
    wait_gone(&vm, "first");
    vm.remote(&plug_second).unwrap();
    check_disk(&vm, "second", "02:01.0");
    vm.power_off();
}

/// The first disk leaves the other slots nothing of the 2 MiB that Linux
/// itself would give the root port, in which four do not fit at all.
#[test]
fn hotplug_a_switch_and_fill_it() {
    for slots in [2, 4] {
        let serials: Vec<_> = (0..slots).map(|n| format!("disk{n}")).collect();
        let images: Vec<_> = serials.iter().map(|serial| image(serial)).collect();
        let vm = Vm::boot("--root-port id=rp0");
        for (n, (image, serial)) in images.iter().zip(&serials).enumerate() {
            let disk = disk(image, serial);
            vm.remote(&if n == 0 {
                format!("plug rp0 --switch id=sw0,ports={slots} {disk},bus=sw0.0")
            } else {
                format!("plug sw0.{n} {disk}")
            })
            .unwrap();
            for (n, serial) in serials[..=n].iter().enumerate() {
                check_disk(&vm, serial, &format!("02:0{n}.0"));
            }
        }
        vm.remote("unplug rp0").unwrap();
        vm.wait("! test -e /sys/bus/pci/devices/0000:01:00.0");
        wait_gone(&vm, "disk.");
        vm.power_off();
    }
}

#[test]
fn power_button_reaches_the_guest() {
    let mut vm = Vm::boot("");
    assert_eq!(
        vm.sh("cat /sys/class/input/event0/device/name"),
        "Power Button"
    );
    // The shell has the device open before it goes on; an event is 24 bytes.
    vm.sh("exec 3</dev/input/event0; (head -c 24 <&3; poweroff -f) >/dev/null 2>&1 &");
    vm.remote("shutdown").unwrap();
    assert!(vm.exited().success());
}

#[test]
fn reboot_with_virtio_iommu() {
    check_reboot("virtio");
}

#[cfg(target_arch = "x86_64")]
#[test]
fn reboot_with_vtd() {
    check_reboot("intel");
}

/// That a disk behind an IOMMU keeps what was written before a reboot.
fn check_reboot(iommu: &str) {
    let image = image("");
    let mut vm = Vm::boot_to_reboot(&format!(
        "--cpus 4 --iommu {iommu} --root-port id=rp0,iommu=on {},bus=rp0",
        disk(&image, "vmm0")
    ));
    let boot = vm.agent.boot_id().unwrap();
    vm.sh("echo mark > /dev/vda && sync");
    vm.stop("reboot");
    vm.wait_boot(&boot);
    assert_eq!(vm.sh("head -c 4 /dev/vda"), "mark");
    vm.power_off();
}

#[test]
fn sigterm_stops_the_vm() {
    let mut vm = Vm::boot("");
    let sockets = [vm.path("api"), vm.path("vsock")];
    assert!(sockets.iter().all(|socket| socket.exists()));
    let kill = Command::new("kill").arg(vm.pid().to_string()).status();
    assert!(kill.unwrap().success());
    assert!(vm.exited().success());
    assert!(!sockets.iter().any(|socket| socket.exists()));
}

#[cfg(target_os = "linux")]
#[test]
fn seccomp_filters_every_thread() {
    let image = image("");
    let dir = TempDir::new().unwrap();
    let vm = Vm::boot(&format!(
        "--cpus 2 --root-port id=rp0,iommu=on --root-port id=rp1 {},bus=rp0 \
         --net socket={},bus=rp1",
        disk(&image, "vmm0"),
        pingable(&dir).display()
    ));
    for thread in fs::read_dir(format!("/proc/{}/task", vm.pid())).unwrap() {
        let status = fs::read_to_string(thread.unwrap().path().join("status")).unwrap();
        assert!(status.contains("\nSeccomp:\t2\n"), "{status}");
    }
    vm.power_off();
}

#[cfg(target_arch = "aarch64")]
#[test]
fn arm64_refuses_what_it_lacks() {
    // Linux 6.8 takes no die from the PPTT, which tells it the topology.
    assert_refused("--cpus dies=2", "use sockets=N");
    assert_refused("--iommu intel", "is for x86-64 guests");
}

#[cfg(target_os = "macos")]
#[test]
fn macos_refuses_what_it_lacks() {
    assert_refused("--shared-memory", "need Linux");
    assert_refused("--vfio device=0000:01:00.0", "need Linux");
    assert_refused("--vfio-user socket=/nonexistent", "need Linux");
    assert_refused("--fs socket=/nonexistent,tag=share", "need Linux");
    assert_refused("--net tap=tap0", "has no taps");
    assert_refused("--seccomp on", "no system call filters");
    assert_refused("--seccomp log", "no system call filters");
}

#[test]
fn nested_off_hides_virtualization() {
    let vm = Vm::boot("--nested off");
    if X86_64 {
        vm.sh("! grep -qwE 'svm|vmx' /proc/cpuinfo");
    } else {
        // An arm64 kernel has KVM built in, for when it starts at EL2.
        vm.sh("dmesg | grep 'started at EL1' && ! test -e /dev/kvm");
    }
    vm.power_off();
}

/// Boots a guest that can have guests, with build/nested.cpio over the guest
/// image: omega-vmm, and in /nested what it boots.
fn boot_nesting(args: &str) -> Vm {
    let image = build().join("nested.cpio");
    Vm::boot(&format!(
        "--nested on --initramfs {} {args}",
        image.display()
    ))
}

/// The guest's guests check a disk behind an IOMMU, as `disk_behind_an_iommu`
/// does: one of their omega-vmm's, then the guest's own, passed through.
#[test]
#[ignore = "needs a host that allows nesting: cargo xtask e2e nested"]
fn nested_guests_have_disks() {
    let image = image("");
    let vm = boot_nesting(&format!(
        "--cpus 2 --memory 6G --root-port id=rp0,iommu=on {},bus=rp0",
        disk(&image, "vmm0")
    ));
    let boot = |device: &str| {
        vm.sh(&format!(
            "omega-vmm --nested off --no-reboot --cpus 2 \
             --kernel /nested/vmlinuz --initramfs /nested/guest.cpio \
             --root-port id=rp0,iommu=on {device},bus=rp0 \
             --cmdline 'console=ttyS0 panic=-1 iommu.strict=1 \
             run=\"e2e-guest virtio-blk --serial vmm0 --sectors {SECTORS}\"' \
             | tee /dev/console | grep '^e2e: exit 0'"
        ));
    };
    vm.sh(&format!("truncate -s {} /tmp/disk.img", SECTORS << 9));
    boot("--disk path=/tmp/disk.img,serial=vmm0");

    // The virtio-iommu does not remap interrupts.
    let address = vm.sh(
        "echo 1 > /sys/module/iommufd/parameters/allow_unsafe_interrupts
         cd $(realpath /sys/block/vda/device/..)
         echo vfio-pci > driver_override
         echo ${PWD##*/} > driver/unbind
         echo ${PWD##*/} > /sys/bus/pci/drivers_probe
         echo ${PWD##*/}",
    );
    boot(&format!("--vfio device={address}"));
    // The tests are in the nested image of arm64 only.
    #[cfg(target_arch = "aarch64")]
    vm.sh("ip link set lo up
         E2E_BUILD=/nested E2E_BIN=/bin /nested/e2e/e2e-bin guest_memory_hotplug --exact \
         --ignored --nocapture >/dev/console 2>&1");
    vm.power_off();
}

/// How a Mac tests what is for arm64 Linux: all the workspace's tests, and
/// these, on the omega-vmm and the KVM of a guest.
#[cfg(target_arch = "aarch64")]
#[test]
#[ignore = "needs a host that allows nesting: cargo xtask e2e nested"]
fn nested_guest_passes_all_tests() {
    let mut vm = boot_nesting("--cpus 4 --memory 6G");
    vm.agent.set_timeout(Some(Duration::from_mins(10)));
    vm.sh("nested-suite >/dev/console 2>&1");
    vm.power_off();
}

/// A program of ohm's that serves a chip, until dropped.
#[cfg(target_arch = "aarch64")]
struct Chip(Child);

#[cfg(target_arch = "aarch64")]
impl Chip {
    fn serve(name: &str, dir: &TempDir, serial: &str) -> (Self, String) {
        let bin = std::env::var_os("OHM_BIN").expect("OHM_BIN, the directory of ohm's chips");
        let addr = format!("unix:{}/{serial}", dir.as_path().display());
        let mut command = Command::new(PathBuf::from(bin).join(name));
        command.args(["--pcie-link", &addr, &format!("+serial={serial}")]);
        (Self(command.spawn().unwrap()), addr)
    }
}

#[cfg(target_arch = "aarch64")]
impl Drop for Chip {
    fn drop(&mut self) {
        drop(self.0.kill());
        drop(self.0.wait());
    }
}

/// Runs the test `inner` in a guest that hosts guests, on the kernel and
/// image given, with chips to pass through: a virtio-blk disk and two `NVMe`
/// controllers that have a Controller Memory Buffer (CMB). `refused` of their
/// writes are to end at the IOMMU here.
#[cfg(target_arch = "aarch64")]
fn nest_chips(kernel: &str, image: &str, inner: &str, refused: usize) {
    let dir = TempDir::new().unwrap();
    let chips = [
        ("virtio_blk0", "0001"),
        ("nvme0", "0002"),
        ("nvme0", "0003"),
    ];
    let chips = chips.map(|(name, serial)| Chip::serve(name, &dir, serial));
    let mut args = format!(
        "--no-reboot --nested on --cpus 4 --memory 4G --initramfs {}",
        build().join("nested.cpio").display()
    );
    let ports = chips.iter().enumerate().map(|(n, (_, addr))| {
        format!(" --root-port id=rp{n},iommu=on --pcie-link addr={addr},bus=rp{n}")
    });
    args.extend(ports);
    let mut vm = Vm::start(
        &build().join(kernel),
        &build().join(image),
        vm::CMDLINE,
        &args,
    );
    vm.agent.set_timeout(Some(Duration::from_mins(5)));
    // The virtio-iommu does not remap interrupts.
    vm.sh("ip link set lo up
         echo 1 > /sys/module/iommufd/parameters/allow_unsafe_interrupts
         for dev in /sys/bus/pci/devices/0000:[012]1:00.0; do
             echo vfio-pci > $dev/driver_override
             [ ! -e $dev/driver ] || echo ${dev##*/} > $dev/driver/unbind
             echo ${dev##*/} > /sys/bus/pci/drivers_probe
         done");
    vm.sh(&format!(
        "E2E_BUILD=/nested E2E_BIN=/bin /nested/e2e/e2e-bin {inner} --exact --ignored --nocapture \
         >/dev/console 2>&1"
    ));
    assert_eq!(vm.log().matches("not mapped for Write").count(), refused);
    vm.power_off();
}

#[cfg(target_arch = "aarch64")]
#[test]
#[ignore = "needs nesting and ohm's chips: cargo xtask e2e p2p"]
fn p2p_below_a_switch() {
    nest_chips(NEW_KERNEL, "p2p.cpio", "guest_below_a_switch", 2);
}

#[cfg(target_arch = "aarch64")]
#[test]
#[ignore = "needs nesting and ohm's chips: cargo xtask e2e p2p"]
fn p2p_behind_an_iommu() {
    nest_chips(NEW_KERNEL, "p2p.cpio", "guest_behind_an_iommu", 5);
}

#[cfg(target_arch = "aarch64")]
#[test]
#[ignore = "needs nesting and ohm's chips: cargo xtask e2e p2p"]
fn p2p_not_on_an_old_host() {
    nest_chips("vmlinuz", "guest.cpio", "guest_on_an_old_host", 1);
}

/// The kernel of `tools/fetch.sh p2p`.
#[cfg(target_arch = "aarch64")]
const NEW_KERNEL: &str = "vmlinuz-p2p";

/// What omega-vmm logs on a host whose VFIO exports no BARs.
#[cfg(target_os = "linux")]
const NO_DMA_BUFS: &str = "this kernel exports no BARs as dma-bufs";

/// Boots a guest with the chips `nest_chips` gives this one below a switch,
/// each on a port of its own.
#[cfg(target_os = "linux")]
fn boot_chips(root_port: &str) -> Vm {
    Vm::boot(&format!(
        "--shared-memory --cpus 2 --root-port id=rp0{root_port} \
         --switch id=sw0,bus=rp0,ports=3 --vfio device=0000:01:00.0,bus=sw0.0 \
         --vfio device=0000:11:00.0,bus=sw0.1 --vfio device=0000:21:00.0,bus=sw0.2"
    ))
}

/// The address of the chip on port `n`.
#[cfg(target_os = "linux")]
#[track_caller]
fn chip(vm: &Vm, n: u8) -> String {
    vm.wait(&format!(
        "cd /sys/bus/pci/devices/0000:02:0{n}.0 && ls -d 0000:*:00.0"
    ))
}

/// Has the virtio-blk disk reach the CMB of the last controller until that is
/// unplugged, and sees that it does not after, though this host has it yet.
#[cfg(target_os = "linux")]
#[track_caller]
fn check_reached_until_gone(vm: &Vm) {
    let peer = chip(vm, 2);
    vm.sh(&format!(
        "(e2e-guest peer-dma {peer} reached-until-gone; echo $? >/tmp/status) \
         >/dev/console 2>&1 &"
    ));
    vm.wait("test -e /tmp/waits || test -e /tmp/status");
    vm.sh("test -e /tmp/waits");
    vm.remote("unplug sw0.2").unwrap();
    vm.sh("touch /tmp/gone");
    assert_eq!(vm.wait("cat /tmp/status"), "0");
    vm.remote("plug sw0.2 --vfio device=0000:21:00.0").unwrap();
    vm.sh(&format!(
        "e2e-guest peer-dma {} intact >/dev/console",
        chip(vm, 2)
    ));
}

/// Without an IOMMU: through Linux's p2pmem, each way, then at addresses of
/// the test's choice.
#[cfg(target_os = "linux")]
#[test]
#[ignore = "p2p_below_a_switch runs it in a guest"]
fn guest_below_a_switch() {
    let vm = boot_chips("");
    let (a, b) = (chip(&vm, 1), chip(&vm, 2));
    for (bdf, peer) in [(&a, &b), (&b, &a)] {
        vm.sh(&format!("e2e-guest p2pmem {bdf} {peer} >/dev/console"));
    }
    check_reached_until_gone(&vm);
    assert!(!vm.log().contains(NO_DMA_BUFS));
    vm.power_off();
}

/// Only what the guest maps there is in reach, though ACS has the switch
/// redirect what the disk sends.
#[cfg(target_os = "linux")]
#[test]
#[ignore = "p2p_behind_an_iommu runs it in a guest"]
fn guest_behind_an_iommu() {
    let vm = boot_chips(",iommu=on");
    check_reached_until_gone(&vm);
    assert!(!vm.log().contains(NO_DMA_BUFS));
    vm.power_off();
}

/// The devices work, but not peer-to-peer, of which the log has one warning.
#[cfg(target_os = "linux")]
#[test]
#[ignore = "p2p_not_on_an_old_host runs it in a guest"]
fn guest_on_an_old_host() {
    let vm = boot_chips("");
    vm.sh(&format!(
        "e2e-guest peer-dma {} unreached >/dev/console",
        chip(&vm, 2)
    ));
    assert_eq!(vm.log().matches(NO_DMA_BUFS).count(), 1);
    vm.power_off();
}

/// A distribution as it comes: Ubuntu's cloud image, its own kernel and
/// initrd, and cloud-init, which starts `guest-agent` from a seed disk.
#[test]
#[ignore = "needs Ubuntu's cloud image: cargo xtask e2e ubuntu"]
fn ubuntu_boots_from_its_disk() {
    // A seed made on macOS loses the agent's mode.
    const USER_DATA: &str = "#cloud-config
runcmd:
  - mount -o ro LABEL=cidata /mnt
  - install -m 755 /mnt/guest-agent /usr/local/bin/
  - guest-agent
";
    let image = build().join("cloudimg");
    let dir = TempDir::new().unwrap();
    let seed = dir.as_path().join("seed");
    fs::create_dir_all(&seed).unwrap();
    fs::write(seed.join("user-data"), USER_DATA).unwrap();
    fs::write(seed.join("meta-data"), "instance-id: e2e\n").unwrap();
    fs::copy(build().join("guest-agent"), seed.join("guest-agent")).unwrap();
    // The disk's copy is a clone where it can be, and keeps the holes.
    let script = if cfg!(target_os = "macos") {
        "cp -c $0/disk.raw . && hdiutil makehybrid -quiet -iso -joliet \
         -default-volume-name cidata -o seed.iso seed"
    } else {
        "cp --reflink=auto --sparse=always $0/disk.raw . && \
         genisoimage -quiet -volid cidata -joliet -rock -output seed.iso seed"
    };
    let made = Command::new("sh")
        .args(["-c", script])
        .arg(fs::canonicalize(&image).unwrap())
        .current_dir(dir.as_path())
        .status();
    assert!(made.unwrap().success());

    // Without a NIC, nothing waits for the network; and no getty takes the
    // console.
    let vm = Vm::start(
        &image.join("vmlinuz"),
        &image.join("initrd"),
        "console=ttyS0 root=LABEL=cloudimg-rootfs ro panic=-1 iommu.strict=1 \
         systemd.mask=systemd-networkd-wait-online.service systemd.mask=serial-getty@ttyS0.service",
        &format!(
            "--no-reboot --cpus 2 --memory 2G --root-port id=root --root-port id=seed \
             --disk path={0}/disk.raw,bus=root --disk path={0}/seed.iso,readonly=on,bus=seed",
            dir.as_path().display()
        ),
    );
    let driver = vm.sh(
        "disk=$(lsblk -no PKNAME $(findmnt -no SOURCE /)); realpath /sys/block/$disk/device/driver",
    );
    assert!(driver.ends_with("/virtio_blk"), "{driver}");
    // The disk has the modules of the kernel it was booted with.
    vm.sh("ls /lib/modules/$(uname -r)/kernel");
    vm.power_off();
}
