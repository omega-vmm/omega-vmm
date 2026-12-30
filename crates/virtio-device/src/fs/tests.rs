use super::*;
use crate::device::COMMON_FEATURES;
use crate::tests::Bench;
use crate::vhost_user::mock::{FILL, GOOD, Script, alias};
use crate::vhost_user::tests::{RAM, Served};
use pci_testing::{Function, HOST, iova};
use std::path::PathBuf;
use std::process::{Child, Command};
use std::time::{Duration, Instant};
use virtio_testing::{Driver, Virtio};

const TWO: NonZeroU8 = NonZeroU8::new(2).unwrap();
/// The queue for requests that overtake others, and that of the others.
const REQUESTS: u16 = 1;

/// Its backend knows nothing of FUSE, but fills what it is to write.
const VIRTIO: Virtio<Served> = Virtio {
    new: || {
        let script = Script { queues: 3, ..GOOD };
        Served::with(script, |socket, ram| {
            VhostUser::fs(socket, "share", TWO, ram)
        })
    },
    id: VIRTIO_ID_FS as u16,
    features: COMMON_FEATURES,
    sizes: &[QUEUE_SIZE; 3],
    nop_queue: REQUESTS,
    nop: |d| (vec![d.buffer(40, false), d.buffer(16, true)], 16),
    drain: |_| (),
};

virtio_testing::tests!(transport, &VIRTIO;
    pci_identity,
    structure_capabilities,
    common_configuration_out_of_reset,
    offered_features_are_defined_and_complete,
    device_configuration_is_readable_before_features_ok,
    used_buffer_notifications_take_the_queue_vector,
    nothing_without_bus_master,
    nothing_after_reset,
);

#[test]
fn the_configuration_has_the_tag_and_the_queues() {
    let mut d = Driver::ready((VIRTIO.new)(), COMMON_FEATURES);
    let bytes: Vec<u8> = (0..40).map(|i| d.device_cfg(i, 1) as u8).collect();
    let mut want = b"share".to_vec();
    want.resize(36, 0);
    want.extend([2, 0, 0, 0]);
    assert_eq!(bytes, want);
    let reply = d.buffer(16, true);
    assert_eq!(d.run(2, &[reply]), 16);
    assert_eq!(d.mem(reply.addr, 16), [FILL; 16]);
}

#[test]
fn a_tag_must_fit() {
    let ram = GuestMemoryMmap::default();
    for tag in ["", &"t".repeat(37)] {
        let refused = VhostUser::fs(Path::new("/none"), tag, TWO, &ram);
        assert!(refused.unwrap_err().to_string().contains("1 to 36 bytes"));
    }
}

/// virtiofsd, which shares a directory of its own.
#[derive(Debug)]
struct Virtiofsd {
    process: Child,
    dir: PathBuf,
}

impl Virtiofsd {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("virtiofsd-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("shared")).unwrap();
        let process = Command::new("/usr/libexec/virtiofsd")
            .args(["--sandbox", "none", "--socket-path"])
            .arg(dir.join("socket"))
            .arg("--shared-dir")
            .arg(dir.join("shared"))
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while !dir.join("socket").exists() {
            assert!(Instant::now() < deadline, "virtiofsd does not listen");
            std::thread::sleep(Duration::from_millis(10));
        }
        Self { process, dir }
    }
}

impl Drop for Virtiofsd {
    fn drop(&mut self) {
        drop(self.process.kill());
        drop(self.process.wait());
        drop(std::fs::remove_dir_all(&self.dir));
    }
}

/// A FUSE request: its header's length, opcode and node, then `body`.
fn request(opcode: u32, node: u64, body: &[u8]) -> Vec<u8> {
    let mut bytes = (40 + body.len() as u32).to_le_bytes().to_vec();
    bytes.extend(opcode.to_le_bytes());
    bytes.extend(7_u64.to_le_bytes());
    bytes.extend(node.to_le_bytes());
    bytes.resize(40, 0);
    bytes.extend(body);
    bytes
}

/// Sends `request` and waits for the reply: its error and what follows.
fn ask(d: &mut Driver<Bench>, request: &[u8]) -> (i32, Vec<u8>) {
    let send = d.data(request, 0);
    let reply = d.buffer(256, true);
    d.add(REQUESTS, &[send, reply]);
    d.kick(REQUESTS);
    // To look before the interrupt would tell the device that none is needed.
    let deadline = Instant::now() + Duration::from_secs(5);
    while d.dev.take_msis().is_empty() {
        assert!(Instant::now() < deadline, "no interrupt");
        std::thread::sleep(Duration::from_millis(1));
    }
    let (_, len) = d.take_used(REQUESTS).expect("a reply");
    let len = len as usize;
    let bytes = d.mem(reply.addr, len);
    assert_eq!(bytes[..4], (len as u32).to_le_bytes());
    assert_eq!(bytes[8..16], 7_u64.to_le_bytes(), "to another request");
    let error = i32::from_le_bytes(bytes[4..8].try_into().unwrap());
    (error, bytes[16..].to_vec())
}

/// Starts a session and makes a directory: over resets and pauses, on the
/// server that people will use.
#[test]
#[ignore = "needs virtiofsd"]
fn virtiofsd_serves_it() {
    const FUSE_MKDIR: u32 = 9;
    const FUSE_INIT: u32 = 26;
    let server = Virtiofsd::new();
    let mem = guest_ram::shared(&[RAM]).unwrap();
    let ram = alias(&mem, iova(HOST));
    let socket = server.dir.join("socket");
    let one = NonZeroU8::MIN;
    let dev = VhostUser::fs(&socket, "share", one, &ram).unwrap();
    let bench = Bench::with_ram(Box::new(dev), &ram, mem);
    let mut d = Driver::new(bench);
    let features = d.device_features();
    d.start(features);
    for round in 0..3 {
        // Of FUSE 7.31, with no flags.
        let init = [7_u32, 31, 0, 0].map(u32::to_le_bytes);
        let (error, reply) = ask(&mut d, &request(FUSE_INIT, 0, init.as_flattened()));
        assert_eq!((error, &reply[..4]), (0, &7_u32.to_le_bytes()[..]));
        for step in ["before", "after"] {
            let name = format!("{round}-{step}");
            let mode = [0o755_u32, 0].map(u32::to_le_bytes);
            let body = [mode.as_flattened(), name.as_bytes(), &[0]].concat();
            assert_eq!(ask(&mut d, &request(FUSE_MKDIR, 1, &body)).0, 0);
            assert!(server.dir.join("shared").join(name).is_dir());
            d.dev.cfg_write(pci_spec::COMMAND, 0x3, pci_spec::CMD_MEM);
            let on = pci_spec::CMD_MEM | pci_spec::CMD_BUS_MASTER;
            d.dev.cfg_write(pci_spec::COMMAND, 0x3, on);
            assert_eq!(d.status() & 0x40, 0, "needs a reset");
        }
        d.restart();
    }
}
