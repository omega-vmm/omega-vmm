//! The REST API on `--api-socket`: the VM's configuration, its power button,
//! its metrics, and its hot-plug ports, each of which takes a device by PUT
//! and gives it up by DELETE.
//!
//!   GET    /v1/vm                  the VM, as `omega-vmm --config` takes it
//!   GET    /v1/vm/memory           how much it has, may have and was asked to
//!   PUT    /v1/vm/memory           ask the guest to have as much as `requested`
//!   POST   /v1/vm/power-button     press it, for the guest to shut down
//!   GET    /v1/metrics             what it counts, for Prometheus
//!   GET    /v1/ports               every port, in tree order
//!   GET    /v1/ports/{id}          one port
//!   GET    /v1/ports/{id}/device   what is in it
//!   PUT    /v1/ports/{id}/device   hot-plug a device, and anything below it,
//!                                  into an empty port
//!   DELETE /v1/ports/{id}/device   press the attention button; the port is
//!                                  `ejecting` until the guest powers it off
//!   POST   /v1/ports/{id}/errors   the port detects an error, such as
//!                                  `"bad-tlp"`, and reports it by AER
//!
//! Errors are `{"error": "<why>"}`.

use crate::device_factory::DeviceFactory;
use crate::fabric::{Error, Fabric};
use crate::host::Features;
use crate::prometheus::Metrics;
use anyhow::{Result, anyhow};
use log::{info, warn};
use machine::Line;
use serde::Serialize;
use serde_json::{Value, json};
use std::io::{Cursor, Read};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::thread;
use tiny_http::{Header, Method, Request, Response, Server};
use virtio_device::HotplugMemory;
use vm_config::{MemoryRequest, PortError};

/// Larger than any device's JSON.
const BODY_MAX: u64 = 1 << 20;

/// What the API controls.
#[derive(Debug)]
pub(crate) struct Vmm {
    pub fabric: Arc<Fabric>,
    pub host: Features,
    pub factory: DeviceFactory,
    /// As it was started.
    pub vm: vm_config::Vm,
    pub hotplug_memory: Option<Arc<HotplugMemory>>,
    /// Presses the button when raised.
    pub power_button: Line,
    pub metrics: Arc<Metrics>,
}

pub(crate) fn serve(path: &Path, vmm: Vmm) -> Result<()> {
    unix_socket::remove_stale(path)?;
    let server = Server::http_unix(path).map_err(|e| anyhow!("{}: {e}", path.display()))?;
    info!("API on {}", path.display());
    let content = |of: &str| Header::from_bytes("Content-Type", of).unwrap();
    let json = content("application/json");
    let prometheus = content("text/plain; version=0.0.4");
    let (metrics, fabric) = (Arc::clone(&vmm.metrics), Arc::clone(&vmm.fabric));
    // Each request on a thread of its own, for a client may never finish
    // sending one; those that have arrived are handled one at a time.
    let handling = Arc::new(Mutex::new(vmm));
    thread::spawn(move || {
        for mut request in server.incoming_requests() {
            let handling = Arc::clone(&handling);
            let (metrics, fabric) = (Arc::clone(&metrics), Arc::clone(&fabric));
            let (json, prometheus) = (json.clone(), prometheus.clone());
            let answer = move || {
                // Even while another request is handled.
                if *request.method() == Method::Get && request.url() == "/v1/metrics" {
                    let response = Response::from_string(metrics.text(fabric.counts()))
                        .with_header(prometheus);
                    return respond(request, response);
                }
                let (status, reply) = match read_body(&mut request) {
                    Ok(body) => {
                        let vmm = handling.lock().unwrap();
                        let (method, url) = (request.method().as_str(), request.url());
                        handle(&vmm, method, url, &body)
                    }
                    Err(refused) => refused,
                };
                let response = Response::from_string(reply.to_string())
                    .with_status_code(status)
                    .with_header(json);
                respond(request, response);
            };
            if let Err(e) = thread::Builder::new().name("api".into()).spawn(answer) {
                warn!("API: {e}");
            }
        }
    });
    Ok(())
}

fn respond(request: Request, response: Response<Cursor<Vec<u8>>>) {
    if let Err(e) = request.respond(response) {
        warn!("API: {e}");
    }
}

fn read_body(request: &mut Request) -> Result<String, (u16, Value)> {
    let mut body = String::new();
    let mut reader = request.as_reader().take(BODY_MAX + 1);
    (reader.read_to_string(&mut body)).map_err(|e| error(400, e))?;
    if body.len() as u64 > BODY_MAX {
        return Err(error(413, format!("a body of more than {BODY_MAX} bytes")));
    }
    Ok(body)
}

fn error(status: u16, why: impl std::fmt::Display) -> (u16, Value) {
    (status, json!({ "error": why.to_string() }))
}

fn handle(vmm: &Vmm, method: &str, url: &str, body: &str) -> (u16, Value) {
    let fabric = &vmm.fabric;
    let path: Vec<&str> = url.trim_matches('/').split('/').collect();
    let reply = match (method, path.as_slice()) {
        ("GET", ["v1", "vm"]) => {
            let vm = vm_config::Vm {
                pci: fabric.config(),
                ..vmm.vm.clone()
            };
            // A path of the kernel's may be one that JSON cannot give.
            match serde_json::to_value(vm) {
                Ok(vm) => Ok((200, vm)),
                Err(e) => return error(500, e),
            }
        }
        ("GET", ["v1", "vm", "memory"]) => vmm.memory().map(|m| (200, json(m))),
        ("PUT", ["v1", "vm", "memory"]) => serde_json::from_str::<MemoryRequest>(body)
            .map_err(|e| Error::Invalid(e.into()))
            .and_then(|request| vmm.request_memory(request.requested))
            .map(|m| (202, json(m))),
        ("POST", ["v1", "vm", "power-button"]) => {
            vmm.power_button.raise();
            info!("power button pressed");
            Ok((202, json!({})))
        }
        ("GET", ["v1", "ports"]) => Ok((200, json(fabric.ports()))),
        ("GET", ["v1", "ports", id]) => fabric.port(id).map(|p| (200, json(p))),
        ("GET", ["v1", "ports", id, "device"]) => fabric.device(id).map(|d| (200, json(d))),
        ("PUT", ["v1", "ports", id, "device"]) => serde_json::from_str::<vm_config::Device>(body)
            .map_err(|e| Error::Invalid(e.into()))
            .and_then(|dev| vmm.plug(id, dev))
            .map(|p| (201, json(p))),
        ("DELETE", ["v1", "ports", id, "device"]) => vmm.unplug(id).map(|p| (202, json(p))),
        ("POST", ["v1", "ports", id, "errors"]) => serde_json::from_str::<String>(body)
            .map_err(|e| Error::Invalid(e.into()))
            .and_then(|name| (name.parse::<PortError>()).map_err(|e| Error::Invalid(e.into())))
            .and_then(|error| vmm.inject(id, error))
            .map(|p| (200, json(p))),
        (
            _,
            ["v1", "vm" | "metrics" | "ports"]
            | ["v1", "vm", "memory" | "power-button"]
            | ["v1", "ports", _]
            | ["v1", "ports", _, "device" | "errors"],
        ) => {
            return error(405, format!("{method} {url} is not allowed"));
        }
        _ => return error(404, format!("no resource {url}")),
    };
    reply.unwrap_or_else(|e| {
        let status = match e {
            Error::NoPort(_) | Error::Empty(_) => 404,
            Error::Occupied(_) => 409,
            Error::Invalid(_) => 400,
        };
        error(status, e)
    })
}

fn json(value: impl Serialize) -> Value {
    serde_json::to_value(value).unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host;
    use guest_ram::HotplugBlocks;
    use hypervisor::Arch;
    use machine::Arch as _;
    use omega_remote::request;
    use pci::dma::Ram;
    use pci::recording_msi_sender;
    use seccomp::Seccomp;
    use std::io::{self, Write};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::net::UnixStream;
    use std::sync::mpsc;
    use std::time::Duration;
    use vm_config::{Iommu, MemoryHotplug, RootPort, Size, State};
    use vm_memory::GuestAddress;

    fn setup() -> Vmm {
        setup_on(host::HERE)
    }

    fn setup_on(host: Features) -> Vmm {
        setup_with(host, false)
    }

    /// The first port's devices are behind an IOMMU if `iommu`.
    fn setup_with(host: Features, iommu: bool) -> Vmm {
        let mem = vm_memory::GuestMemoryMmap::from_ranges(&[(GuestAddress(0), 0x1000)]).unwrap();
        let fabric = Fabric::new(Arch::MAP.ecam, machine::mmio64(46), Arc::new(()));
        let msi_sender = recording_msi_sender().0;
        let factory = DeviceFactory::new(&fabric, &Arch::MAP, msi_sender, mem, Seccomp::On, 1);
        let rp = |id: &str, iommu| {
            vm_config::Device::RootPort(RootPort {
                id: id.into(),
                iommu,
                numa: 0,
                device: None,
            })
        };
        let pci = vec![rp("rp0", iommu), rp("rp1", false)];
        fabric.boot(&factory, pci, Iommu::Virtio).unwrap();
        let vm = vm_config::Vm {
            kernel: "bzImage".into(),
            initramfs: Vec::new(),
            cmdline: "console=ttyS0".into(),
            memory: Size(1 << 30),
            memory_hotplug: None,
            shared_memory: false,
            cpus: "2".parse().unwrap(),
            nested: None,
            numa: Vec::new(),
            iommu: Iommu::Virtio,
            pci: Vec::new(),
        };
        Vmm {
            fabric,
            host,
            factory,
            vm,
            hotplug_memory: None,
            power_button: Line::new(|| {}),
            metrics: Arc::default(),
        }
    }

    #[test]
    fn vm_and_ports() {
        let vmm = setup();
        let (status, body) = handle(&vmm, "GET", "/v1/vm", "");
        assert_eq!(status, 200);
        assert_eq!(body["memory"], "1G");
        assert_eq!(
            body["pci"][1],
            json!({"type": "root_port", "id": "rp1", "device": null})
        );

        let (status, body) = handle(&vmm, "GET", "/v1/ports", "");
        assert_eq!(status, 200);
        assert_eq!(body.as_array().unwrap().len(), 2);
        let (_, rp1) = handle(&vmm, "GET", "/v1/ports/rp1", "");
        assert_eq!(
            rp1,
            json!({"id": "rp1", "address": "0000:00:02.0", "slot": 2, "buses": [17, 32],
                   "state": "empty", "device": null})
        );
        assert_eq!(vmm.fabric.port("rp0").unwrap().state, State::Empty);
    }

    #[test]
    fn a_path_that_is_not_utf8_is_an_error() {
        let mut vmm = setup();
        vmm.vm.kernel = std::ffi::OsStr::from_bytes(b"vmlinuz-\xff").into();
        let (status, body) = handle(&vmm, "GET", "/v1/vm", "");
        assert_eq!(status, 500);
        let error = body["error"].as_str().unwrap();
        assert!(error.contains("UTF-8"), "{error}");
    }

    #[test]
    fn a_device_is_in_its_port_until_it_goes() {
        let vmm = setup();
        let device = |url: &str| handle(&vmm, "GET", url, "").1["device"].clone();
        let sw0 = json!({"type": "switch", "id": "sw0", "ports": [null, null]});
        let sw1 = json!({"type": "switch", "id": "sw1", "ports": [null]});
        for (port, dev) in [("rp1", &sw0), ("sw0.1", &sw1)] {
            let url = format!("/v1/ports/{port}/device");
            assert_eq!(handle(&vmm, "PUT", &url, &dev.to_string()).0, 201);
        }
        let mut both = sw0;
        both["ports"][1] = sw1.clone();
        assert_eq!(device("/v1/ports/rp1"), both);
        assert_eq!(device("/v1/ports/sw0.1"), sw1);
        assert_eq!(
            handle(&vmm, "GET", "/v1/vm", "").1["pci"][1]["device"],
            both
        );

        // The guest has not powered the slot on, so the device goes at once.
        assert_eq!(handle(&vmm, "DELETE", "/v1/ports/rp1/device", "").0, 202);
        assert_eq!(device("/v1/ports/rp1"), Value::Null);
        assert_eq!(
            handle(&vmm, "GET", "/v1/vm", "").1["pci"][1]["device"],
            Value::Null
        );
        assert_eq!(handle(&vmm, "GET", "/v1/ports/sw0.1", "").0, 404);
    }

    #[test]
    fn an_occupied_port_takes_no_other_device() {
        let vmm = setup();
        let switch = |id| json!({"type": "switch", "id": id, "ports": [null]});
        let put = |id| handle(&vmm, "PUT", "/v1/ports/rp0/device", &switch(id).to_string());

        assert_eq!(put("old").0, 201);
        let (code, body) = put("new");
        assert_eq!(code, 409, "{body}");
        assert_eq!(body["error"], "rp0 is occupied: unplug its device first");
        let (_, device) = handle(&vmm, "GET", "/v1/ports/rp0/device", "");
        assert_eq!(device, switch("old"));
    }

    /// Nor, wherever it is, does it start one: its server is not there.
    #[test]
    fn no_fs_goes_behind_an_iommu() {
        let vmm = setup_with(Features::linux::<Arch>(), true);
        let fs = json!({"type": "fs", "socket": "/none.sock", "tag": "share"});
        let switch = |id, dev: &Value| json!({"type": "switch", "id": id, "ports": [dev, null]});
        let put = |port: &str, dev: &Value| {
            let url = format!("/v1/ports/{port}/device");
            let (code, body) = handle(&vmm, "PUT", &url, &dev.to_string());
            (code, body["error"].as_str().unwrap_or_default().to_owned())
        };
        let refused = |port, dev: &Value, why| {
            let (code, error) = put(port, dev);
            assert_eq!(code, 400);
            assert!(error.contains(why), "{port}: {error}");
        };
        refused("rp0", &fs, "would bypass the IOMMU");
        refused("rp0", &switch("sw0", &fs), "would bypass the IOMMU");
        assert_eq!(put("rp0", &switch("sw0", &Value::Null)).0, 201);
        refused("sw0.1", &fs, "would bypass the IOMMU");
        // Its memory is not shared.
        refused("rp1", &fs, "takes --shared-memory");
    }

    #[derive(Debug)]
    struct NoVcpus;

    impl HotplugBlocks for NoVcpus {
        fn map(&self, _: u64) -> io::Result<()> {
            Ok(())
        }
        fn unmap(&self, _: u64) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn the_guest_is_asked_for_a_size() {
        const GIB: u64 = 1 << 30;
        let mut vmm = setup_with(Features::linux::<Arch>(), false);
        let url = "/v1/vm/memory";
        let none = json!({"error": "this VM has no --memory-hotplug"});
        assert_eq!(handle(&vmm, "GET", url, ""), (400, none));

        let region = 4 * GIB..5 * GIB;
        let all = guest_ram::private(&[0..0x1000, region.clone()]).unwrap();
        let ram = Ram::with_hotplug(all, region.clone(), 2 << 20);
        let memory = HotplugMemory::new(ram, region, 2 << 20, Arc::new(NoVcpus), 0);
        vmm.hotplug_memory = Some(Arc::new(memory));
        let max = Size(2 * GIB);
        vmm.vm.memory_hotplug = Some(MemoryHotplug { max, numa: 0 });
        let ask = |size: &str| {
            let body = json!({ "requested": size }).to_string();
            handle(&vmm, "PUT", url, &body)
        };
        let asked = json!({"boot": "1G", "max": "2G", "requested": "1536M", "size": "1G"});
        assert_eq!(ask("1536M"), (202, asked.clone()));
        assert_eq!(handle(&vmm, "GET", url, ""), (200, asked));
        for (size, why) in [
            ("3G", "3G of memory: this VM can have from 1G to 2G"),
            ("512M", "512M of memory: this VM can have from 1G to 2G"),
            (
                "1025M",
                "1025M of memory: it must be a multiple of 2M more than 1G",
            ),
        ] {
            assert_eq!(ask(size), (400, json!({ "error": why })));
        }
        assert_eq!(ask("1G").0, 202);
        assert_eq!(handle(&vmm, "PUT", url, r#"{"size": "2G"}"#).0, 400);
        assert_eq!(handle(&vmm, "DELETE", url, "").0, 405);

        let fs = r#"{"type": "fs", "socket": "/none.sock", "tag": "share"}"#;
        let (_, refused) = handle(&vmm, "PUT", "/v1/ports/rp0/device", fs);
        assert_eq!(refused, json!({ "error": vm_config::NO_FS }));
    }

    #[test]
    fn the_power_button() {
        let (tx, pressed) = mpsc::channel();
        let vmm = Vmm {
            power_button: Line::new(move || tx.send(()).unwrap()),
            ..setup()
        };
        assert_eq!(handle(&vmm, "GET", "/v1/vm/power-button", "").0, 405);
        assert!(pressed.try_recv().is_err(), "not pressed");
        assert_eq!(handle(&vmm, "POST", "/v1/vm/power-button", "").0, 202);
        assert_eq!(pressed.try_iter().count(), 1);
    }

    #[test]
    fn errors_say_why() {
        let vmm = setup();
        let status = |method, url, body| handle(&vmm, method, url, body).0;
        assert_eq!(status("GET", "/v1/ports/rp9", ""), 404);
        assert_eq!(status("GET", "/v1/ports/rp0/device", ""), 404);
        assert_eq!(status("DELETE", "/v1/ports/rp0/device", ""), 404);
        assert_eq!(status("PUT", "/v1/ports/rp0/device", "{"), 400);
        let disk = r#"{"type": "disk", "path": "/none.img"}"#;
        let (code, body) = handle(&vmm, "PUT", "/v1/ports/rp0/device", disk);
        assert_eq!(code, 400);
        let why = body["error"].as_str().unwrap();
        assert!(why.contains("/none.img"), "{body}");
        let rp = r#"{"type": "root_port", "id": "rp2"}"#;
        assert_eq!(status("PUT", "/v1/ports/rp0/device", rp), 400);
        assert_eq!(status("PUT", "/v1/ports/rp9/device", rp), 404);
        assert_eq!(status("DELETE", "/v1/ports/rp0", ""), 405);
        assert_eq!(status("POST", "/v1/ports/rp0/errors", r#""bad-tlp""#), 200);
        assert_eq!(status("POST", "/v1/ports/rp0/errors", r#""bad""#), 400);
        assert_eq!(status("POST", "/v1/ports/rp9/errors", r#""bad-tlp""#), 404);
        assert_eq!(status("GET", "/v1/ports/rp0/errors", ""), 405);
        assert_eq!(status("POST", "/v1/vm", ""), 405);
        assert_eq!(status("POST", "/v1/metrics", ""), 405);
        assert_eq!(status("GET", "/v2/vm", ""), 404);
    }

    #[test]
    fn a_device_the_host_lacks_is_not_plugged_in() {
        const SHARE: &str = "it maps the guest's memory, which takes --shared-memory";
        let user = json!({"type": "vfio_user", "socket": "/none.sock"});
        let below = json!({"type": "switch", "id": "sw0", "ports": [user]});
        let tap = json!({"type": "net", "tap": "none"});
        let (linux, macos) = (Features::linux::<Arch>(), Features::macos::<Arch>());
        for (host, device, why) in [
            (linux, &user, format!("vfio-user /none.sock: {SHARE}")),
            (linux, &below, format!("switch sw0: {SHARE}")),
            (
                macos,
                &user,
                format!("vfio-user /none.sock: {}", host::NO_VFIO),
            ),
            (macos, &below, format!("switch sw0: {}", host::NO_VFIO)),
            (
                macos,
                &tap,
                "macOS has no taps: give a network device a socket".to_owned(),
            ),
        ] {
            let vmm = setup_on(host);
            let url = "/v1/ports/rp0/device";
            let answer = handle(&vmm, "PUT", url, &device.to_string());
            assert_eq!(answer, (400, json!({"error": why})));
            assert_eq!(handle(&vmm, "GET", url, "").0, 404, "still empty");
        }
    }

    #[test]
    fn a_client_that_stalls_holds_up_no_other() {
        let vmm = setup();
        let socket =
            std::env::temp_dir().join(format!("omega-vmm-api-{}.sock", std::process::id()));
        serve(&socket, vmm).unwrap();
        let put = "PUT /v1/ports/rp0/device HTTP/1.1\r\nHost: vmm\r\n";
        let mut stalled = UnixStream::connect(&socket).unwrap();
        write!(stalled, "{put}Content-Length: 5000\r\n\r\n{{").unwrap();
        let mut large = UnixStream::connect(&socket).unwrap();
        let len = BODY_MAX + 1;
        write!(
            large,
            "{put}Connection: close\r\nContent-Length: {len}\r\n\r\n"
        )
        .unwrap();
        large.write_all(&vec![b' '; len as usize]).unwrap();
        for client in [&large, &stalled] {
            client
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
        }
        let mut status = [0; 12];
        large.read_exact(&mut status).unwrap();
        assert_eq!(&status, b"HTTP/1.1 413");
        let ports = request(&socket, "GET", "/v1/ports", None).unwrap();
        assert_eq!(ports[0]["id"], "rp0");
        std::fs::remove_file(&socket).unwrap();
    }

    #[test]
    fn requests_over_the_socket() {
        let vmm = setup();
        let dir = std::env::temp_dir().join(format!("omega-vmm-api-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("api.sock");
        serve(&socket, vmm).unwrap();
        let ports = request(&socket, "GET", "/v1/ports", None).unwrap();
        assert_eq!(ports[0]["id"], "rp0");
        let dev = json!({"type": "switch", "id": "sw0", "ports": []});
        let err = request(&socket, "PUT", "/v1/ports/rp0/device", Some(&dev)).unwrap_err();
        assert_eq!(err.to_string(), "switch sw0 needs 1 to 32 ports");
        drop(std::fs::remove_dir_all(&dir));
    }
}
