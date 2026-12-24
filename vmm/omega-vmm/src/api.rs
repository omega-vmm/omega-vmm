//! The REST API on `--api-socket`: the VM's configuration, and its hot-plug
//! ports, each of which takes a device by PUT and gives it up by DELETE.
//!
//!   GET    /v1/vm                  the VM, as `omega-vmm --config` takes it
//!   GET    /v1/ports               every port, in tree order
//!   GET    /v1/ports/{id}          one port
//!   GET    /v1/ports/{id}/device   what is in it
//!   PUT    /v1/ports/{id}/device   hot-plug a device, and anything below it;
//!                                  into an occupied port, in place of its
//!                                  device: the link is down until the guest
//!                                  powers the slot off and on
//!   DELETE /v1/ports/{id}/device   press the attention button; the port is
//!                                  `ejecting` until the guest powers it off
//!   POST   /v1/ports/{id}/errors   the port detects an error, such as
//!                                  `"bad-tlp"`, and reports it by AER
//!
//! Errors are `{"error": "<why>"}`.

use crate::device_manager::{DeviceManager, Error};
use anyhow::{Result, anyhow};
use log::{info, warn};
use serde::Serialize;
use serde_json::{Value, json};
use std::io::Read;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::thread;
use tiny_http::{Header, Request, Response, Server};
use vmm_api::config::{Device, PortError, Vm};

/// Larger than any device's JSON.
const BODY_MAX: u64 = 1 << 20;

pub(crate) fn serve(path: &Path, device_manager: Arc<DeviceManager>, vm: Vm) -> Result<()> {
    pcie_link::remove_stale_socket(path)?;
    let server = Server::http_unix(path).map_err(|e| anyhow!("{}: {e}", path.display()))?;
    info!("API on {}", path.display());
    let json = Header::from_bytes("Content-Type", "application/json").unwrap();
    // Each request on a thread of its own, for a client may never finish
    // sending one; those that have arrived are handled one at a time.
    let handling = Arc::new(Mutex::new((device_manager, vm)));
    thread::spawn(move || {
        for mut request in server.incoming_requests() {
            let (handling, json) = (Arc::clone(&handling), json.clone());
            let answer = move || {
                let (status, reply) = match read_body(&mut request) {
                    Ok(body) => {
                        let vmm = handling.lock().unwrap();
                        let (method, url) = (request.method().as_str(), request.url());
                        handle(&vmm.0, &vmm.1, method, url, &body)
                    }
                    Err(refused) => refused,
                };
                let response = Response::from_string(reply.to_string())
                    .with_status_code(status)
                    .with_header(json);
                if let Err(e) = request.respond(response) {
                    warn!("API: {e}");
                }
            };
            if let Err(e) = thread::Builder::new().name("api".into()).spawn(answer) {
                warn!("API: {e}");
            }
        }
    });
    Ok(())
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

fn handle(
    device_manager: &DeviceManager,
    vm: &Vm,
    method: &str,
    url: &str,
    body: &str,
) -> (u16, Value) {
    let path: Vec<&str> = url.trim_matches('/').split('/').collect();
    let reply = match (method, path.as_slice()) {
        ("GET", ["v1", "vm"]) => Ok((
            200,
            json(Vm {
                pci: device_manager.config(),
                ..vm.clone()
            }),
        )),
        ("GET", ["v1", "ports"]) => Ok((200, json(device_manager.ports()))),
        ("GET", ["v1", "ports", id]) => device_manager.port(id).map(|p| (200, json(p))),
        ("GET", ["v1", "ports", id, "device"]) => device_manager.device(id).map(|d| (200, json(d))),
        ("PUT", ["v1", "ports", id, "device"]) => serde_json::from_str::<Device>(body)
            .map_err(|e| Error::Invalid(e.into()))
            .and_then(|dev| device_manager.plug(id, &dev))
            .map(|p| (201, json(p))),
        ("DELETE", ["v1", "ports", id, "device"]) => {
            device_manager.unplug(id).map(|p| (202, json(p)))
        }
        ("POST", ["v1", "ports", id, "errors"]) => serde_json::from_str::<PortError>(body)
            .map_err(|e| Error::Invalid(e.into()))
            .and_then(|error| device_manager.inject(id, error))
            .map(|p| (200, json(p))),
        (
            _,
            ["v1", "vm" | "ports"] | ["v1", "ports", _] | ["v1", "ports", _, "device" | "errors"],
        ) => {
            return error(405, format!("{method} {url} is not allowed"));
        }
        _ => return error(404, format!("no resource {url}")),
    };
    reply.unwrap_or_else(|e| {
        let status = match e {
            Error::NoPort(_) | Error::Empty(_) => 404,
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
    use std::io::Write;
    use std::os::unix::net::UnixStream;
    use std::time::Duration;
    use vm_memory::GuestAddress;
    use vmm_api::config::{Iommu, RootPort, Size, State};
    use vmm_api::request;
    use vmm_pci::{IoEvents, recording_irq};
    use vmm_seccomp::Seccomp;

    fn setup() -> (Arc<DeviceManager>, Vm) {
        let mem = vm_memory::GuestMemoryMmap::from_ranges(&[(GuestAddress(0), 0x1000)]).unwrap();
        let device_manager = DeviceManager::new(
            recording_irq().0,
            mem,
            IoEvents::new(|_, _| {}),
            Seccomp::On,
        );
        let rp = |id: &str| {
            Device::RootPort(RootPort {
                id: id.into(),
                iommu: false,
                numa: 0,
                device: None,
            })
        };
        let pci = vec![rp("rp0"), rp("rp1")];
        device_manager.boot(&pci, Iommu::Virtio).unwrap();
        let vm = Vm {
            kernel: "bzImage".into(),
            initramfs: Vec::new(),
            cmdline: "console=ttyS0".into(),
            memory: Size(1 << 30),
            cpus: "2".parse().unwrap(),
            numa: Vec::new(),
            iommu: Iommu::Virtio,
            pci: Vec::new(),
        };
        (device_manager, vm)
    }

    #[test]
    fn vm_and_ports() {
        let (device_manager, vm) = setup();
        let (status, body) = handle(&device_manager, &vm, "GET", "/v1/vm", "");
        assert_eq!(status, 200);
        assert_eq!(body["memory"], "1G");
        assert_eq!(
            body["pci"][1],
            json!({"type": "root_port", "id": "rp1", "device": null})
        );

        let (status, body) = handle(&device_manager, &vm, "GET", "/v1/ports", "");
        assert_eq!(status, 200);
        assert_eq!(body.as_array().unwrap().len(), 2);
        let (_, rp1) = handle(&device_manager, &vm, "GET", "/v1/ports/rp1", "");
        assert_eq!(
            rp1,
            json!({"id": "rp1", "address": "0000:00:02.0", "slot": 2, "buses": [17, 32],
                   "state": "empty", "device": null})
        );
        assert_eq!(device_manager.port("rp0").unwrap().state, State::Empty);
    }

    #[test]
    fn errors_say_why() {
        let (device_manager, vm) = setup();
        let status = |method, url, body| handle(&device_manager, &vm, method, url, body).0;
        assert_eq!(status("GET", "/v1/ports/rp9", ""), 404);
        assert_eq!(status("GET", "/v1/ports/rp0/device", ""), 404);
        assert_eq!(status("DELETE", "/v1/ports/rp0/device", ""), 404);
        assert_eq!(status("PUT", "/v1/ports/rp0/device", "{"), 400);
        let missing = r#"{"type": "vfio_user", "socket": "/nonexistent.sock"}"#;
        let (code, body) = handle(&device_manager, &vm, "PUT", "/v1/ports/rp0/device", missing);
        assert_eq!(code, 400);
        assert!(
            body["error"]
                .as_str()
                .unwrap()
                .contains("/nonexistent.sock")
        );
        let rp = r#"{"type": "root_port", "id": "rp2"}"#;
        assert_eq!(status("PUT", "/v1/ports/rp0/device", rp), 400);
        assert_eq!(status("PUT", "/v1/ports/rp9/device", rp), 404);
        assert_eq!(status("DELETE", "/v1/ports/rp0", ""), 405);
        assert_eq!(status("POST", "/v1/ports/rp0/errors", r#""bad-tlp""#), 200);
        assert_eq!(status("POST", "/v1/ports/rp0/errors", r#""bad""#), 400);
        assert_eq!(status("POST", "/v1/ports/rp9/errors", r#""bad-tlp""#), 404);
        assert_eq!(status("GET", "/v1/ports/rp0/errors", ""), 405);
        assert_eq!(status("POST", "/v1/vm", ""), 405);
        assert_eq!(status("GET", "/v2/vm", ""), 404);
    }

    #[test]
    fn a_client_that_stalls_holds_up_no_other() {
        let (device_manager, vm) = setup();
        let socket = std::env::temp_dir().join(format!("vmm-api-{}.sock", std::process::id()));
        serve(&socket, device_manager, vm).unwrap();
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
        let (device_manager, vm) = setup();
        let dir = std::env::temp_dir().join(format!("vmm-api-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("api.sock");
        serve(&socket, device_manager, vm).unwrap();
        let ports = request(&socket, "GET", "/v1/ports", None).unwrap();
        assert_eq!(ports[0]["id"], "rp0");
        let dev = json!({"type": "switch", "id": "sw0", "ports": []});
        let err = request(&socket, "PUT", "/v1/ports/rp0/device", Some(&dev)).unwrap_err();
        assert_eq!(err.to_string(), "switch sw0 needs 1 to 32 ports");
        drop(std::fs::remove_dir_all(&dir));
    }
}
